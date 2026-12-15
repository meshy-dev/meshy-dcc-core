use super::*;

use std::cell::{Cell, RefCell};

thread_local! {
    /// Digests of the images a simulated process still runs on this test's
    /// thread. Windows can rename such an image but refuses to delete it.
    static RUNNING_IMAGES: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// How the next apply on this test's thread stops after it writes a
    /// prepared copy.
    static INTERRUPT_AFTER_PREPARE: Cell<Option<Interrupt>> = const { Cell::new(None) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interrupt {
    /// The process is killed: nothing after this point runs.
    Kill,
    /// The step fails and the apply returns its error.
    Fail,
}

/// Stop an apply right after it writes a prepared copy, once.
pub(super) fn interrupt_after_prepare() -> Result<(), UpdateError> {
    match INTERRUPT_AFTER_PREPARE.with(Cell::take) {
        None => Ok(()),
        Some(Interrupt::Fail) => Err(UpdateError::Stage(
            "injected failure after a prepared copy".into(),
        )),
        Some(Interrupt::Kill) => {
            std::panic::resume_unwind(Box::new("killed after a prepared copy"))
        }
    }
}

/// Run one apply that stops right after its first prepared copy.
fn apply_server_interrupted(binary_name: &str, current: &Path, interrupt: Interrupt) {
    INTERRUPT_AFTER_PREPARE.with(|next| next.set(Some(interrupt)));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        apply_server(binary_name, current)
    }));
    let reached = INTERRUPT_AFTER_PREPARE.with(Cell::take).is_none();
    assert!(
        reached,
        "{interrupt:?}: the apply never wrote a prepared copy"
    );
    match interrupt {
        Interrupt::Kill => assert!(result.is_err(), "the apply was not killed"),
        Interrupt::Fail => {
            let error = result.expect("a failure is not a kill").unwrap_err();
            assert!(error.to_string().contains("injected failure"), "{error}");
        }
    }
}

/// Whether a simulated process still runs the image at `path`.
pub(super) fn image_still_runs(path: &Path) -> bool {
    RUNNING_IMAGES.with(|images| {
        let images = images.borrow();
        !images.is_empty() && sha256_file(path).is_ok_and(|digest| images.contains(&digest))
    })
}

/// Start a simulated process from the image at `path`; returns its digest.
fn run_image(path: &Path) -> String {
    let digest = sha256_file(path).unwrap();
    RUNNING_IMAGES.with(|images| images.borrow_mut().insert(digest.clone()));
    digest
}

fn exit_image(digest: &str) {
    RUNNING_IMAGES.with(|images| images.borrow_mut().remove(digest));
}

/// Files beside `target` named `<target><suffix>.<nonce>`.
fn unique_siblings(target: &Path, suffix: &str) -> Vec<PathBuf> {
    let prefix = format!("{}{suffix}.", target.file_name().unwrap().to_string_lossy());
    let mut found: Vec<_> = std::fs::read_dir(target.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect();
    found.sort();
    found
}

fn committed_sets(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(COMMITTED_SET_PREFIX)
        })
        .map(|entry| entry.path())
        .collect()
}

fn stage_server(binary_name: &str, current: &Path, downloaded: &Path) {
    let target = UpdateTarget::CurrentExecutable;
    stage_update_set_for_build_with_timeout(
        binary_name,
        current,
        "1.0.0",
        &[UpdateSetSource {
            downloaded,
            target: &target,
            expected_sha256: &sha256_file(downloaded).unwrap(),
        }],
        UPDATE_LOCK_TIMEOUT,
    )
    .unwrap();
}

fn apply_server(binary_name: &str, current: &Path) -> Result<bool, UpdateError> {
    apply_staged_update_set_for_build_with_timeout(
        binary_name,
        current,
        "1.0.0",
        UPDATE_LOCK_TIMEOUT,
    )
}

fn unique_name(label: &str) -> String {
    format!(
        "meshy-dcc-updater-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn write_fixture(root: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = root.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn installation_root(binary_name: &str, current_exe: &Path) -> PathBuf {
    let current_exe = canonical_existing(current_exe).unwrap();
    installation_staging_dir(binary_name, &current_exe).unwrap()
}

#[test]
fn hard_linked_server_shares_the_cli_stage_across_consecutive_updates() {
    let temp = tempfile::tempdir().unwrap();
    let cli = write_fixture(temp.path(), &cli_name(), b"old");
    let server = temp.path().join(server_name());
    std::fs::hard_link(&cli, &server).unwrap();
    let name = unique_name("linked-server");
    for (stage, launch, bytes) in [(&cli, &server, b"one"), (&server, &cli, b"two")] {
        let next = write_fixture(temp.path(), "download", bytes);
        stage_server(&name, stage, &next);
        assert!(staged_update_pending(&name, launch));
        assert!(apply_staged_binary_update_for_build(&name, launch, "1.0.0").unwrap());
        assert!(is_server_alias(&server));
        assert_eq!(std::fs::read(&server).unwrap(), bytes);
        assert_eq!(std::fs::read(&cli).unwrap(), bytes);
        assert!(!staged_update_pending(&name, launch));
    }
    std::fs::remove_dir_all(staging_dir(&name).unwrap()).unwrap();
}

#[test]
fn restarting_the_linked_server_recovers_the_backed_up_cli() {
    check_linked_server_recovery(CliState::Original);
    check_linked_server_recovery(CliState::BackedUp);
    check_linked_server_recovery(CliState::Replaced);
}

enum CliState {
    Original,
    BackedUp,
    Replaced,
}

fn check_linked_server_recovery(state: CliState) {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let cli = write_fixture(&dir, &cli_name(), b"old");
    let server = dir.join(server_name());
    std::fs::hard_link(&cli, &server).unwrap();
    let next = write_fixture(&dir, "download", b"new");
    let name = unique_name("interrupted-link");
    stage_server(&name, &cli, &next);
    let pending = installation_root(&name, &cli).join(PENDING_SET_DIR);

    let retained = HashSet::new();
    let (prepared, backup) = transaction_paths(&cli, &cli_name(), &retained).unwrap();
    std::fs::copy(&next, &prepared).unwrap();
    let mut entries = vec![JournalEntry {
        target: cli.clone(),
        prepared,
        backup,
        had_original: true,
        original_sha256: Some(sha256_file(&cli).unwrap()),
        expected_sha256: sha256_file(&next).unwrap(),
        restore_by_link: false,
    }];
    let (source, alias) = plan_server_link(&mut entries, &cli, &retained)
        .unwrap()
        .unwrap();
    std::fs::hard_link(source, alias).unwrap();
    let journal = UpdateJournal {
        state: JournalState::Applying,
        entries,
    };
    write_json_atomic(&pending.join(JOURNAL_FILE), &journal).unwrap();
    let [alias, primary] = journal.entries.as_slice() else {
        panic!()
    };
    std::fs::rename(&server, &alias.backup).unwrap();
    std::fs::rename(&alias.prepared, &server).unwrap();
    if !matches!(state, CliState::Original) {
        std::fs::rename(&cli, &primary.backup).unwrap();
        assert!(!cli.exists());
    }
    assert_eq!(std::fs::read(&server).unwrap(), b"new");

    // An independent replacement with the same content must not take over
    // the pending transaction.
    std::fs::remove_file(&server).unwrap();
    std::fs::copy(&next, &server).unwrap();
    assert!(!staged_update_pending(&name, &server));
    std::fs::remove_file(&server).unwrap();
    std::fs::hard_link(&primary.prepared, &server).unwrap();
    if matches!(state, CliState::Replaced) {
        std::fs::rename(&primary.prepared, &cli).unwrap();
    }
    let running = std::fs::File::open(&server).unwrap();
    assert!(staged_update_pending(&name, &server));
    apply_staged_binary_update_for_build(&name, &server, "1.0.0").unwrap();
    assert!(is_server_alias(&server));
    assert_eq!(
        same_file::Handle::from_file(running).unwrap(),
        same_file::Handle::from_path(&cli).unwrap()
    );
    assert_eq!(std::fs::read(&cli).unwrap(), b"new");
    assert!(!pending.exists());
    assert!(!primary.backup.exists());
    assert!(!alias.backup.exists());
    std::fs::remove_dir_all(staging_dir(&name).unwrap()).unwrap();
}

#[test]
fn cli_update_leaves_a_distinct_server_alone_even_if_the_bytes_match() {
    let temp = tempfile::tempdir().unwrap();
    let cli = write_fixture(temp.path(), &cli_name(), b"old");
    let server = write_fixture(temp.path(), &server_name(), b"old");
    let next = write_fixture(temp.path(), "download", b"new");
    let name = unique_name("distinct-server");
    stage_server(&name, &cli, &next);
    assert!(!staged_update_pending(&name, &server));
    assert!(apply_server(&name, &cli).unwrap());
    assert_eq!(std::fs::read(&server).unwrap(), b"old");
    assert!(!is_server_alias(&server));
    std::fs::remove_dir_all(staging_dir(&name).unwrap()).unwrap();
}

#[cfg(unix)]
#[test]
fn server_symlink_follows_the_updated_cli_without_becoming_a_regular_file() {
    let temp = tempfile::tempdir().unwrap();
    let cli = write_fixture(temp.path(), &cli_name(), b"old");
    let server = temp.path().join(server_name());
    std::os::unix::fs::symlink(cli_name(), &server).unwrap();
    let next = write_fixture(temp.path(), "download", b"new");
    let name = unique_name("symlink-server");
    stage_server(&name, &server, &next);
    assert!(apply_server(&name, &cli).unwrap());
    assert!(server.is_symlink());
    assert!(is_server_alias(&server));
    assert_eq!(std::fs::read(&server).unwrap(), b"new");
    std::fs::remove_dir_all(staging_dir(&name).unwrap()).unwrap();
}

#[test]
fn server_link_follows_only_the_primary_and_survives_rollback() {
    let temp = tempfile::tempdir().unwrap();
    let cli = write_fixture(temp.path(), &cli_name(), b"old");
    let server = temp.path().join(server_name());
    std::fs::hard_link(&cli, &server).unwrap();
    let prepared = write_fixture(temp.path(), "prepared", b"new");
    let mut entries = vec![JournalEntry {
        target: temp.path().join("other"),
        prepared: prepared.clone(),
        backup: temp.path().join("backup"),
        had_original: true,
        original_sha256: Some(sha256_file(&cli).unwrap()),
        expected_sha256: sha256_file(&prepared).unwrap(),
        restore_by_link: false,
    }];
    let retained = HashSet::new();
    assert_eq!(
        plan_server_link(&mut entries, &cli, &retained).unwrap(),
        None
    );
    assert_eq!(entries.len(), 1);
    entries[0].target = cli.clone();
    let (source, alias) = plan_server_link(&mut entries, &cli, &retained)
        .unwrap()
        .unwrap();
    std::fs::hard_link(source, alias).unwrap();
    let journal = UpdateJournal {
        state: JournalState::Applying,
        entries,
    };
    apply_entries(&journal).unwrap();
    assert_eq!(std::fs::read(&server).unwrap(), b"new");
    rollback(&journal).unwrap();
    assert_eq!(std::fs::read(&server).unwrap(), b"old");
    assert!(is_server_alias(&server));
}

#[test]
fn stage_set_rejects_missing_and_hash_mismatch_without_marker() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let missing = temp.path().join("missing.exe");
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("invalid");
    let error = stage_update_set_for(
        &binary_name,
        &current,
        &[UpdateSetSource {
            downloaded: &missing,
            target: &target,
            expected_sha256: &"0".repeat(64),
        }],
    )
    .unwrap_err();
    assert!(error.to_string().contains("missing"));
    assert!(
        !installation_root(&binary_name, &current)
            .join(PENDING_SET_DIR)
            .exists()
    );

    let downloaded = write_fixture(temp.path(), "new.exe", b"new-server");
    let error = stage_update_set_for(
        &binary_name,
        &current,
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &"f".repeat(64),
        }],
    )
    .unwrap_err();
    assert!(matches!(error, UpdateError::ChecksumMismatch { .. }));
    assert!(
        !installation_root(&binary_name, &current)
            .join(PENDING_SET_DIR)
            .exists()
    );
}

#[test]
fn single_binary_update_rejects_tampered_staged_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc.exe", b"old-cli");
    let downloaded = write_fixture(temp.path(), "cli.download", b"new-cli");
    let expected_sha256 = sha256_file(&downloaded).unwrap();
    let binary_name = unique_name("tampered-single");

    stage_verified_binary_update_for(&binary_name, &current, &downloaded, &expected_sha256)
        .unwrap();
    let staged = installation_root(&binary_name, &current)
        .join(PENDING_SET_DIR)
        .join("component-0.bin");
    std::fs::write(staged, b"tampered-cli").unwrap();

    let error = apply_staged_binary_update_for(&binary_name, &current).unwrap_err();

    assert!(matches!(error, UpdateError::RejectedStagedUpdate { .. }));
    assert_eq!(std::fs::read(&current).unwrap(), b"old-cli");
    assert!(
        !installation_root(&binary_name, &current)
            .join(PENDING_SET_DIR)
            .exists()
    );
    assert!(!apply_staged_binary_update_for(&binary_name, &current).unwrap());
}

#[test]
fn single_binary_update_rejects_staged_sibling_components() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let sibling = write_fixture(temp.path(), "meshy-dcc-host.exe", b"old-host");
    let server_download = write_fixture(temp.path(), "server.download", b"new-server");
    let host_download = write_fixture(temp.path(), "host.download", b"new-host");
    let server_sha = sha256_file(&server_download).unwrap();
    let host_sha = sha256_file(&host_download).unwrap();
    let current_target = UpdateTarget::CurrentExecutable;
    let sibling_target = UpdateTarget::Sibling {
        file_name: "meshy-dcc-host.exe".into(),
    };
    let binary_name = unique_name("foreign-set");
    stage_update_set_for(
        &binary_name,
        &current,
        &[
            UpdateSetSource {
                downloaded: &server_download,
                target: &current_target,
                expected_sha256: &server_sha,
            },
            UpdateSetSource {
                downloaded: &host_download,
                target: &sibling_target,
                expected_sha256: &host_sha,
            },
        ],
    )
    .unwrap();

    let error = apply_staged_binary_update_for(&binary_name, &current).unwrap_err();

    assert!(matches!(error, UpdateError::RejectedStagedUpdate { .. }));
    assert!(error.to_string().contains("single binary"));
    assert_eq!(std::fs::read(&current).unwrap(), b"old-server");
    assert_eq!(std::fs::read(sibling).unwrap(), b"old-host");
    assert!(
        !installation_root(&binary_name, &current)
            .join(PENDING_SET_DIR)
            .exists()
    );
}

#[test]
fn clearing_a_staged_binary_update_preserves_the_current_executable() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc.exe", b"old-cli");
    let downloaded = write_fixture(temp.path(), "cli.download", b"new-cli");
    let expected_sha256 = sha256_file(&downloaded).unwrap();
    let binary_name = unique_name("clear-single");
    stage_verified_binary_update_for(&binary_name, &current, &downloaded, &expected_sha256)
        .unwrap();

    clear_staged_binary_update_for(&binary_name, &current).unwrap();

    assert!(!apply_staged_binary_update_for(&binary_name, &current).unwrap());
    assert_eq!(std::fs::read(current).unwrap(), b"old-cli");
}

#[test]
fn sibling_target_rejects_windows_ads_and_ambiguous_names() {
    for file_name in [
        "host.exe:stream",
        "host.exe.",
        "host.exe ",
        "host name.exe",
        "host\n.exe",
        "..\\host.exe",
    ] {
        assert!(
            validate_sibling_name(file_name).is_err(),
            "unsafe sibling target was accepted: {file_name:?}"
        );
    }
    validate_sibling_name("meshy-dcc.exe").unwrap();
}

#[test]
fn update_set_applies_server_and_cli_together() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let host = write_fixture(temp.path(), "meshy-dcc.exe", b"old-cli");
    let server_download = write_fixture(temp.path(), "server.download", b"new-server");
    let host_download = write_fixture(temp.path(), "cli.download", b"new-cli");
    let server_sha = sha256_file(&server_download).unwrap();
    let host_sha = sha256_file(&host_download).unwrap();
    let current_target = UpdateTarget::CurrentExecutable;
    let host_target = UpdateTarget::Sibling {
        file_name: "meshy-dcc.exe".into(),
    };
    let binary_name = unique_name("apply");
    stage_update_set_for(
        &binary_name,
        &current,
        &[
            UpdateSetSource {
                downloaded: &server_download,
                target: &current_target,
                expected_sha256: &server_sha,
            },
            UpdateSetSource {
                downloaded: &host_download,
                target: &host_target,
                expected_sha256: &host_sha,
            },
        ],
    )
    .unwrap();
    assert!(apply_staged_update_set_for(&binary_name, &current).unwrap());
    assert_eq!(std::fs::read(&current).unwrap(), b"new-server");
    assert_eq!(std::fs::read(&host).unwrap(), b"new-cli");
    assert!(
        !installation_root(&binary_name, &current)
            .join(PENDING_SET_DIR)
            .exists()
    );
}

#[test]
fn update_set_rolls_back_first_component_when_second_replace_fails() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let host = write_fixture(temp.path(), "meshy-dcc.exe", b"old-cli");
    let server_download = write_fixture(temp.path(), "server.download", b"new-server");
    let host_download = write_fixture(temp.path(), "cli.download", b"new-cli");
    let server_sha = sha256_file(&server_download).unwrap();
    let host_sha = sha256_file(&host_download).unwrap();
    let current_target = UpdateTarget::CurrentExecutable;
    let host_target = UpdateTarget::Sibling {
        file_name: "meshy-dcc.exe".into(),
    };
    let binary_name = unique_name("rollback");
    stage_update_set_for(
        &binary_name,
        &current,
        &[
            UpdateSetSource {
                downloaded: &server_download,
                target: &current_target,
                expected_sha256: &server_sha,
            },
            UpdateSetSource {
                downloaded: &host_download,
                target: &host_target,
                expected_sha256: &host_sha,
            },
        ],
    )
    .unwrap();

    // A directory at the deterministic server backup path forces the
    // second replacement to fail after the sibling CLI was installed.
    // The transaction must restore the already-replaced CLI.
    let blocking_backup = current.with_file_name("meshy-dcc-server.exe.meshy-dcc-backup");
    std::fs::create_dir(&blocking_backup).unwrap();
    let error = apply_staged_update_set_for(&binary_name, &current).unwrap_err();
    assert!(matches!(error, UpdateError::Stage(_)));
    assert!(error.to_string().contains("not a regular file"));
    assert_eq!(std::fs::read(&current).unwrap(), b"old-server");
    assert_eq!(std::fs::read(&host).unwrap(), b"old-cli");
    assert!(
        installation_root(&binary_name, &current)
            .join(PENDING_SET_DIR)
            .is_dir()
    );
    std::fs::remove_dir(&blocking_backup).unwrap();
    std::fs::remove_dir_all(installation_root(&binary_name, &current)).unwrap();
}

#[test]
fn rollback_preserves_original_before_first_rename() {
    let temp = tempfile::tempdir().unwrap();
    let target = write_fixture(temp.path(), "meshy-dcc.exe", b"old-cli");
    let prepared = write_fixture(temp.path(), "meshy-dcc.exe.meshy-dcc-new", b"new-cli");
    let backup = temp.path().join("meshy-dcc.exe.meshy-dcc-backup");
    let original_sha256 = sha256_file(&target).unwrap();
    let expected_sha256 = sha256_file(&prepared).unwrap();
    let journal = UpdateJournal {
        state: JournalState::Applying,
        entries: vec![JournalEntry {
            restore_by_link: false,
            target: target.clone(),
            prepared: prepared.clone(),
            backup,
            had_original: true,
            original_sha256: Some(original_sha256),
            expected_sha256,
        }],
    };

    rollback(&journal).unwrap();

    assert_eq!(std::fs::read(target).unwrap(), b"old-cli");
    assert!(!prepared.exists());
}

#[test]
fn rollback_recovers_rename_before_backup_state_is_journaled() {
    let temp = tempfile::tempdir().unwrap();
    let target = write_fixture(temp.path(), "meshy-dcc.exe", b"old-cli");
    let prepared = write_fixture(temp.path(), "meshy-dcc.exe.meshy-dcc-new", b"new-cli");
    let backup = temp.path().join("meshy-dcc.exe.meshy-dcc-backup");
    let original_sha256 = sha256_file(&target).unwrap();
    let expected_sha256 = sha256_file(&prepared).unwrap();
    std::fs::rename(&target, &backup).unwrap();
    let journal = UpdateJournal {
        state: JournalState::Applying,
        entries: vec![JournalEntry {
            restore_by_link: false,
            target: target.clone(),
            prepared: prepared.clone(),
            backup: backup.clone(),
            had_original: true,
            original_sha256: Some(original_sha256),
            expected_sha256,
        }],
    };

    rollback(&journal).unwrap();

    assert_eq!(std::fs::read(target).unwrap(), b"old-cli");
    assert_eq!(std::fs::read(backup).unwrap(), b"old-cli");
    assert!(!prepared.exists());
}

#[test]
fn rollback_is_idempotent_after_restore_before_journal_removal() {
    let temp = tempfile::tempdir().unwrap();
    let target = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let original_sha256 = sha256_file(&target).unwrap();
    let journal = UpdateJournal {
        state: JournalState::Applying,
        entries: vec![JournalEntry {
            restore_by_link: false,
            target: target.clone(),
            prepared: temp.path().join("meshy-dcc-server.exe.meshy-dcc-new"),
            backup: temp.path().join("meshy-dcc-server.exe.meshy-dcc-backup"),
            had_original: true,
            original_sha256: Some(original_sha256),
            expected_sha256: sha256_bytes(b"new-server"),
        }],
    };

    rollback(&journal).unwrap();
    rollback(&journal).unwrap();

    assert_eq!(std::fs::read(target).unwrap(), b"old-server");
}

#[test]
fn rollback_recovers_each_install_and_restore_write_window() {
    for (label, target_bytes, prepared_bytes) in [
        (
            "installed-before-journal",
            Some(b"new-server".as_slice()),
            None,
        ),
        (
            "restore-copy-before-remove",
            Some(b"new-server".as_slice()),
            Some(b"old-server".as_slice()),
        ),
        (
            "restore-partial-copy",
            Some(b"new-server".as_slice()),
            Some(b"partial".as_slice()),
        ),
        (
            "restore-remove-before-rename",
            None,
            Some(b"old-server".as_slice()),
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("meshy-dcc-server.exe");
        if let Some(bytes) = target_bytes {
            std::fs::write(&target, bytes).unwrap();
        }
        let prepared = temp.path().join("meshy-dcc-server.exe.meshy-dcc-new");
        if let Some(bytes) = prepared_bytes {
            std::fs::write(&prepared, bytes).unwrap();
        }
        let backup = write_fixture(
            temp.path(),
            "meshy-dcc-server.exe.meshy-dcc-backup",
            b"old-server",
        );
        let journal = UpdateJournal {
            state: JournalState::Applying,
            entries: vec![JournalEntry {
                restore_by_link: false,
                target: target.clone(),
                prepared: prepared.clone(),
                backup: backup.clone(),
                had_original: true,
                original_sha256: Some(sha256_bytes(b"old-server")),
                expected_sha256: sha256_bytes(b"new-server"),
            }],
        };

        rollback(&journal).unwrap_or_else(|error| panic!("{label}: {error}"));

        assert_eq!(std::fs::read(target).unwrap(), b"old-server", "{label}");
        assert_eq!(std::fs::read(backup).unwrap(), b"old-server", "{label}");
        assert!(!prepared.exists(), "{label}");
    }
}

#[test]
fn apply_retries_a_partial_pre_journal_prepared_copy() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let downloaded = write_fixture(temp.path(), "server.download", b"new-server");
    let sha = sha256_file(&downloaded).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("partial-prepare");
    stage_update_set_for(
        &binary_name,
        &current,
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &sha,
        }],
    )
    .unwrap();
    std::fs::write(
        current.with_file_name("meshy-dcc-server.exe.meshy-dcc-new"),
        b"partial",
    )
    .unwrap();

    assert!(apply_staged_update_set_for(&binary_name, &current).unwrap());
    assert_eq!(std::fs::read(current).unwrap(), b"new-server");
}

#[test]
fn source_and_older_builds_reexec_but_newer_build_does_not() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let downloaded = write_fixture(temp.path(), "server.download", b"new-server");
    let sha = sha256_file(&downloaded).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("applied-generation");
    stage_update_set_for_build_with_timeout(
        &binary_name,
        &current,
        "1.0.0",
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &sha,
        }],
        UPDATE_LOCK_TIMEOUT,
    )
    .unwrap();

    assert!(
        apply_staged_update_set_for_build_with_timeout(
            &binary_name,
            &current,
            "1.0.0",
            UPDATE_LOCK_TIMEOUT,
        )
        .unwrap()
    );
    assert!(
        apply_staged_update_set_for_build_with_timeout(
            &binary_name,
            &current,
            "1.0.0",
            UPDATE_LOCK_TIMEOUT,
        )
        .unwrap()
    );
    assert!(
        apply_staged_update_set_for_build_with_timeout(
            &binary_name,
            &current,
            "0.9.0",
            UPDATE_LOCK_TIMEOUT,
        )
        .unwrap()
    );
    assert!(
        !apply_staged_update_set_for_build_with_timeout(
            &binary_name,
            &current,
            "2.0.0",
            UPDATE_LOCK_TIMEOUT,
        )
        .unwrap()
    );
}

#[test]
fn older_process_does_not_apply_a_later_generation_marker() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"server-62");
    let server_63 = write_fixture(temp.path(), "server-63.download", b"server-63");
    let server_64 = write_fixture(temp.path(), "server-64.download", b"server-64");
    let sha_63 = sha256_file(&server_63).unwrap();
    let sha_64 = sha256_file(&server_64).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("older-with-new-marker");
    stage_update_set_for_build_with_timeout(
        &binary_name,
        &current,
        "0.19.62",
        &[UpdateSetSource {
            downloaded: &server_63,
            target: &target,
            expected_sha256: &sha_63,
        }],
        UPDATE_LOCK_TIMEOUT,
    )
    .unwrap();
    assert!(
        apply_staged_update_set_for_build_with_timeout(
            &binary_name,
            &current,
            "0.19.62",
            UPDATE_LOCK_TIMEOUT,
        )
        .unwrap()
    );
    stage_update_set_for_build_with_timeout(
        &binary_name,
        &current,
        "0.19.63",
        &[UpdateSetSource {
            downloaded: &server_64,
            target: &target,
            expected_sha256: &sha_64,
        }],
        UPDATE_LOCK_TIMEOUT,
    )
    .unwrap();

    assert!(
        apply_staged_update_set_for_build_with_timeout(
            &binary_name,
            &current,
            "0.19.62",
            UPDATE_LOCK_TIMEOUT,
        )
        .unwrap()
    );
    assert_eq!(std::fs::read(&current).unwrap(), b"server-63");
    assert!(
        apply_staged_update_set_for_build_with_timeout(
            &binary_name,
            &current,
            "0.19.63",
            UPDATE_LOCK_TIMEOUT,
        )
        .unwrap()
    );
    assert_eq!(std::fs::read(current).unwrap(), b"server-64");
}

#[test]
fn committed_recovery_preserves_generation_reexec_decision() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let downloaded = write_fixture(temp.path(), "server.download", b"new-server");
    let original_sha256 = sha256_file(&current).unwrap();
    let expected_sha256 = sha256_file(&downloaded).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("committed-generation");
    stage_update_set_for_build_with_timeout(
        &binary_name,
        &current,
        "1.0.0",
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &expected_sha256,
        }],
        UPDATE_LOCK_TIMEOUT,
    )
    .unwrap();
    let backup = current.with_file_name("meshy-dcc-server.exe.meshy-dcc-backup");
    std::fs::copy(&current, &backup).unwrap();
    std::fs::copy(&downloaded, &current).unwrap();
    let journal = UpdateJournal {
        state: JournalState::Committed,
        entries: vec![JournalEntry {
            restore_by_link: false,
            target: current.clone(),
            prepared: current.with_file_name("meshy-dcc-server.exe.meshy-dcc-new"),
            backup,
            had_original: true,
            original_sha256: Some(original_sha256),
            expected_sha256,
        }],
    };
    let root = installation_root(&binary_name, &current);
    write_json_atomic(&root.join(PENDING_SET_DIR).join(JOURNAL_FILE), &journal).unwrap();

    assert!(
        apply_staged_update_set_for_build_with_timeout(
            &binary_name,
            &current,
            "1.0.0",
            UPDATE_LOCK_TIMEOUT,
        )
        .unwrap()
    );
    assert!(
        !apply_staged_update_set_for_build_with_timeout(
            &binary_name,
            &current,
            "2.0.0",
            UPDATE_LOCK_TIMEOUT,
        )
        .unwrap()
    );
}

#[test]
fn identical_server_generation_never_requests_reexec() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"same-server");
    let downloaded = write_fixture(temp.path(), "server.download", b"same-server");
    let sha = sha256_file(&downloaded).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("identical-generation");
    stage_update_set_for_build_with_timeout(
        &binary_name,
        &current,
        "1.0.0",
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &sha,
        }],
        UPDATE_LOCK_TIMEOUT,
    )
    .unwrap();

    assert!(
        !apply_staged_update_set_for_build_with_timeout(
            &binary_name,
            &current,
            "1.0.0",
            UPDATE_LOCK_TIMEOUT,
        )
        .unwrap()
    );
    assert!(
        !apply_staged_update_set_for_build_with_timeout(
            &binary_name,
            &current,
            "1.0.0",
            UPDATE_LOCK_TIMEOUT,
        )
        .unwrap()
    );
}

#[test]
fn apply_recovers_previous_set_after_stage_swap_crash() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let downloaded = write_fixture(temp.path(), "server.download", b"new-server");
    let sha = sha256_file(&downloaded).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("apply-previous");
    stage_update_set_for(
        &binary_name,
        &current,
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &sha,
        }],
    )
    .unwrap();
    let root = installation_root(&binary_name, &current);
    std::fs::rename(root.join(PENDING_SET_DIR), root.join(PREVIOUS_SET_DIR)).unwrap();

    assert!(apply_staged_update_set_for(&binary_name, &current).unwrap());
    assert_eq!(std::fs::read(current).unwrap(), b"new-server");
    assert!(!root.join(PREVIOUS_SET_DIR).exists());
}

#[test]
fn stage_recovers_previous_set_and_replaces_it_with_new_pending() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let first = write_fixture(temp.path(), "first.download", b"first-server");
    let second = write_fixture(temp.path(), "second.download", b"second-server");
    let first_sha = sha256_file(&first).unwrap();
    let second_sha = sha256_file(&second).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("stage-previous");
    stage_update_set_for(
        &binary_name,
        &current,
        &[UpdateSetSource {
            downloaded: &first,
            target: &target,
            expected_sha256: &first_sha,
        }],
    )
    .unwrap();
    let root = installation_root(&binary_name, &current);
    std::fs::rename(root.join(PENDING_SET_DIR), root.join(PREVIOUS_SET_DIR)).unwrap();

    stage_update_set_for(
        &binary_name,
        &current,
        &[UpdateSetSource {
            downloaded: &second,
            target: &target,
            expected_sha256: &second_sha,
        }],
    )
    .unwrap();

    assert!(!root.join(PREVIOUS_SET_DIR).exists());
    assert!(apply_staged_update_set_for(&binary_name, &current).unwrap());
    assert_eq!(std::fs::read(current).unwrap(), b"second-server");
}

#[test]
fn successful_pending_set_discards_stale_previous_set() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let downloaded = write_fixture(temp.path(), "server.download", b"new-server");
    let sha = sha256_file(&downloaded).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("stale-previous");
    stage_update_set_for(
        &binary_name,
        &current,
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &sha,
        }],
    )
    .unwrap();
    let root = installation_root(&binary_name, &current);
    std::fs::create_dir(root.join(PREVIOUS_SET_DIR)).unwrap();

    assert!(apply_staged_update_set_for(&binary_name, &current).unwrap());
    assert!(!root.join(PREVIOUS_SET_DIR).exists());
}

#[test]
fn staged_sets_are_isolated_by_exact_server_installation() {
    let temp = tempfile::tempdir().unwrap();
    let first_dir = temp.path().join("first");
    let second_dir = temp.path().join("second");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::create_dir_all(&second_dir).unwrap();
    let first = write_fixture(&first_dir, "meshy-dcc-server.exe", b"old-first");
    let second = write_fixture(&second_dir, "meshy-dcc-server.exe", b"old-second");
    let downloaded = write_fixture(temp.path(), "server.download", b"new-server");
    let sha = sha256_file(&downloaded).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("bound");
    stage_update_set_for(
        &binary_name,
        &first,
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &sha,
        }],
    )
    .unwrap();
    stage_update_set_for(
        &binary_name,
        &second,
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &sha,
        }],
    )
    .unwrap();

    let first_root = installation_root(&binary_name, &first);
    let second_root = installation_root(&binary_name, &second);
    assert_ne!(first_root, second_root);
    assert!(first_root.join(PENDING_SET_DIR).is_dir());
    assert!(second_root.join(PENDING_SET_DIR).is_dir());
    assert!(apply_staged_update_set_for(&binary_name, &second).unwrap());
    assert!(apply_staged_update_set_for(&binary_name, &first).unwrap());
    assert_eq!(std::fs::read(&first).unwrap(), b"new-server");
    assert_eq!(std::fs::read(&second).unwrap(), b"new-server");
}

#[test]
fn installation_lock_times_out_without_blocking_another_installation() {
    let temp = tempfile::tempdir().unwrap();
    let first_dir = temp.path().join("first");
    let second_dir = temp.path().join("second");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::create_dir_all(&second_dir).unwrap();
    let first = write_fixture(&first_dir, "meshy-dcc-server.exe", b"old-first");
    let second = write_fixture(&second_dir, "meshy-dcc-server.exe", b"old-second");
    let downloaded = write_fixture(temp.path(), "server.download", b"new-server");
    let sha = sha256_file(&downloaded).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let source = UpdateSetSource {
        downloaded: &downloaded,
        target: &target,
        expected_sha256: &sha,
    };
    let binary_name = unique_name("file-lock");
    let first_root = installation_root(&binary_name, &first);
    std::fs::create_dir_all(&first_root).unwrap();
    let external_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(first_root.join(TRANSACTION_LOCK_FILE))
        .unwrap();
    FileExt::lock(&external_lock).unwrap();

    stage_update_set_for_with_timeout(&binary_name, &second, &[source], Duration::from_millis(25))
        .unwrap();
    let error = stage_update_set_for_with_timeout(
        &binary_name,
        &first,
        &[source],
        Duration::from_millis(25),
    )
    .unwrap_err();
    assert!(error.to_string().contains("timed out waiting"));
    FileExt::unlock(&external_lock).unwrap();
}

#[test]
fn in_process_installation_lock_times_out_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"old-server");
    let downloaded = write_fixture(temp.path(), "server.download", b"new-server");
    let sha = sha256_file(&downloaded).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("process-lock");
    let canonical = canonical_existing(&current).unwrap();
    let root = installation_staging_dir(&binary_name, &canonical).unwrap();
    let _held = acquire_installation_lock(&root, &canonical, Duration::from_millis(25)).unwrap();

    let error = stage_update_set_for_with_timeout(
        &binary_name,
        &current,
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &sha,
        }],
        Duration::from_millis(25),
    )
    .unwrap_err();
    assert!(error.to_string().contains("in-process update mutex"));
}

#[test]
fn committed_recovery_clears_marker_without_requesting_reexec() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"new-server");
    let downloaded = write_fixture(temp.path(), "server.download", b"new-server");
    let sha = sha256_file(&downloaded).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("committed-recovery");
    stage_update_set_for(
        &binary_name,
        &current,
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &sha,
        }],
    )
    .unwrap();
    let prepared = write_fixture(temp.path(), "server.meshy-dcc-new", b"leftover");
    let backup = write_fixture(temp.path(), "server.meshy-dcc-backup", b"leftover");
    let journal = UpdateJournal {
        state: JournalState::Committed,
        entries: vec![JournalEntry {
            restore_by_link: false,
            target: current.clone(),
            prepared: prepared.clone(),
            backup: backup.clone(),
            had_original: true,
            original_sha256: Some(sha256_file(&backup).unwrap()),
            expected_sha256: sha.clone(),
        }],
    };
    let pending = installation_root(&binary_name, &current).join(PENDING_SET_DIR);
    write_json_atomic(&pending.join(JOURNAL_FILE), &journal).unwrap();

    assert!(!apply_staged_update_set_for(&binary_name, &current).unwrap());
    assert!(!pending.exists());
    assert!(!prepared.exists());
    assert!(!backup.exists());
    assert!(!apply_staged_update_set_for(&binary_name, &current).unwrap());
}

#[test]
fn bootstrap_replaces_missing_or_stale_sibling_after_hash_check() {
    let temp = tempfile::tempdir().unwrap();
    let current = write_fixture(temp.path(), "meshy-dcc-server.exe", b"server");
    let host_download = write_fixture(temp.path(), "host.download", b"new-host");
    let host_sha = sha256_file(&host_download).unwrap();
    let binary_name = unique_name("bootstrap");
    install_verified_sibling(
        &binary_name,
        &current,
        &host_download,
        "meshy-dcc.exe",
        &host_sha,
    )
    .unwrap();
    let host = temp.path().join("meshy-dcc.exe");
    assert_eq!(std::fs::read(&host).unwrap(), b"new-host");
    std::fs::write(&host, b"stale-host").unwrap();
    install_verified_sibling(
        &binary_name,
        &current,
        &host_download,
        "meshy-dcc.exe",
        &host_sha,
    )
    .unwrap();
    assert_eq!(std::fs::read(host).unwrap(), b"new-host");
}

/// Two self-updates in a row while the process of the first still runs: its
/// old image keeps the standard backup name, so the second update takes a
/// unique one. Each kept set is cleaned up once its image is released.
#[test]
fn consecutive_self_updates_use_a_unique_backup_while_the_first_still_runs() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let current = write_fixture(&dir, "meshy-dcc-server.exe", b"server-0");
    let first = write_fixture(&dir, "server-1.download", b"server-1");
    let second = write_fixture(&dir, "server-2.download", b"server-2");
    let binary_name = unique_name("consecutive");
    let root = installation_root(&binary_name, &current);
    let backup = current.with_file_name("meshy-dcc-server.exe.meshy-dcc-backup");

    let server_0 = run_image(&current);
    stage_server(&binary_name, &current, &first);
    assert!(apply_server(&binary_name, &current).unwrap());
    assert_eq!(std::fs::read(&backup).unwrap(), b"server-0");
    assert_eq!(committed_sets(&root).len(), 1);

    let server_1 = run_image(&current);
    stage_server(&binary_name, &current, &second);
    assert!(apply_server(&binary_name, &current).unwrap());
    assert_eq!(std::fs::read(&current).unwrap(), b"server-2");
    assert_eq!(std::fs::read(&backup).unwrap(), b"server-0");
    let unique = unique_siblings(&current, ".meshy-dcc-backup");
    assert_eq!(unique.len(), 1);
    assert_eq!(std::fs::read(&unique[0]).unwrap(), b"server-1");
    assert!(unique_siblings(&current, ".meshy-dcc-new").is_empty());
    let sets = committed_sets(&root);
    assert_eq!(sets.len(), 2);
    let second_entry = sets
        .iter()
        .flat_map(|set| {
            read_json::<UpdateJournal>(&set.join(JOURNAL_FILE))
                .unwrap()
                .entries
        })
        .find(|entry| entry.backup == unique[0])
        .expect("the second set records its unique backup");
    assert_eq!(second_entry.target, current);
    assert_eq!(
        second_entry.original_sha256.as_deref(),
        Some(server_1.as_str())
    );
    assert_eq!(second_entry.expected_sha256, sha256_file(&second).unwrap());

    // A unique backup is checked like the standard one before it is removed.
    std::fs::write(&unique[0], b"replaced").unwrap();
    let error = apply_server(&binary_name, &current).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unrecognized transaction backup"),
        "{error}"
    );
    std::fs::write(&unique[0], b"server-1").unwrap();

    exit_image(&server_0);
    apply_server(&binary_name, &current).unwrap();
    assert!(
        !backup.exists(),
        "the first backup goes once its image is released"
    );
    assert!(unique[0].exists(), "the second old image still runs");
    assert_eq!(committed_sets(&root).len(), 1);

    exit_image(&server_1);
    apply_server(&binary_name, &current).unwrap();
    assert!(unique_siblings(&current, ".meshy-dcc-backup").is_empty());
    assert!(committed_sets(&root).is_empty());
    assert_eq!(std::fs::read(&current).unwrap(), b"server-2");
}

/// A consecutive update that fails after replacing one component restores it
/// from its unique backup; the retry applies once the failure is gone.
#[test]
fn consecutive_update_rolls_back_from_a_unique_backup() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let current = write_fixture(&dir, "meshy-dcc-server.exe", b"server-1");
    let host = write_fixture(&dir, "meshy-dcc.exe", b"cli-1");
    let server_download = write_fixture(&dir, "server.download", b"server-2");
    let host_download = write_fixture(&dir, "cli.download", b"cli-2");
    let binary_name = unique_name("consecutive-rollback");
    let root = installation_root(&binary_name, &current);

    // An earlier update replaced the CLI while its old image kept running.
    let held_backup = write_fixture(&dir, "meshy-dcc.exe.meshy-dcc-backup", b"cli-0");
    let cli_0 = run_image(&held_backup);
    let earlier = root.join(format!("{COMMITTED_SET_PREFIX}earlier"));
    std::fs::create_dir_all(&earlier).unwrap();
    write_json_atomic(
        &earlier.join(JOURNAL_FILE),
        &UpdateJournal {
            state: JournalState::Committed,
            entries: vec![JournalEntry {
                restore_by_link: false,
                target: host.clone(),
                prepared: host.with_file_name("meshy-dcc.exe.meshy-dcc-new"),
                backup: held_backup.clone(),
                had_original: true,
                original_sha256: Some(cli_0.clone()),
                expected_sha256: sha256_file(&host).unwrap(),
            }],
        },
    )
    .unwrap();

    let server_sha = sha256_file(&server_download).unwrap();
    let host_sha = sha256_file(&host_download).unwrap();
    let current_target = UpdateTarget::CurrentExecutable;
    let host_target = UpdateTarget::Sibling {
        file_name: "meshy-dcc.exe".into(),
    };
    stage_update_set_for(
        &binary_name,
        &current,
        &[
            UpdateSetSource {
                downloaded: &server_download,
                target: &current_target,
                expected_sha256: &server_sha,
            },
            UpdateSetSource {
                downloaded: &host_download,
                target: &host_target,
                expected_sha256: &host_sha,
            },
        ],
    )
    .unwrap();

    // The server is swapped last; blocking its backup fails the transaction
    // after the CLI was already replaced.
    let blocking = current.with_file_name("meshy-dcc-server.exe.meshy-dcc-backup");
    std::fs::create_dir(&blocking).unwrap();
    let error = apply_staged_update_set_for(&binary_name, &current)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("update failed (Staging directory error: update backup path is not"),
        "{error}"
    );
    assert_eq!(std::fs::read(&current).unwrap(), b"server-1");
    assert_eq!(std::fs::read(&host).unwrap(), b"cli-1");
    let unique = unique_siblings(&host, ".meshy-dcc-backup");
    assert_eq!(unique.len(), 1, "the CLI was backed up under a unique name");
    assert_eq!(std::fs::read(&unique[0]).unwrap(), b"cli-1");
    assert_eq!(std::fs::read(&held_backup).unwrap(), b"cli-0");

    std::fs::remove_dir(&blocking).unwrap();
    assert!(apply_staged_update_set_for(&binary_name, &current).unwrap());
    assert_eq!(std::fs::read(&current).unwrap(), b"server-2");
    assert_eq!(std::fs::read(&host).unwrap(), b"cli-2");
    assert!(unique_siblings(&host, ".meshy-dcc-backup").is_empty());
    assert!(unique_siblings(&host, ".meshy-dcc-new").is_empty());
    assert_eq!(std::fs::read(&held_backup).unwrap(), b"cli-0");
    assert!(earlier.is_dir());

    exit_image(&cli_0);
    apply_staged_update_set_for(&binary_name, &current).unwrap();
    assert!(!held_backup.exists());
    assert!(committed_sets(&root).is_empty());
}

/// Recovery after an interrupted consecutive update restores the target from
/// the unique backup its journal names, then applies the update again.
#[test]
fn recovery_restores_an_interrupted_consecutive_update_from_its_unique_backup() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let current = write_fixture(&dir, "meshy-dcc-server.exe", b"server-0");
    let first = write_fixture(&dir, "server-1.download", b"server-1");
    let second = write_fixture(&dir, "server-2.download", b"server-2");
    let binary_name = unique_name("consecutive-recovery");
    let root = installation_root(&binary_name, &current);
    let backup = current.with_file_name("meshy-dcc-server.exe.meshy-dcc-backup");

    let server_0 = run_image(&current);
    stage_server(&binary_name, &current, &first);
    assert!(apply_server(&binary_name, &current).unwrap());
    stage_server(&binary_name, &current, &second);

    // The second update stopped after installing the new server and before
    // its commit; the old one sits at a unique backup.
    let interrupted_backup = current.with_file_name("meshy-dcc-server.exe.meshy-dcc-backup.1-1");
    let interrupted_prepared = current.with_file_name("meshy-dcc-server.exe.meshy-dcc-new.1-1");
    std::fs::rename(&current, &interrupted_backup).unwrap();
    std::fs::copy(&second, &current).unwrap();
    write_json_atomic(
        &root.join(PENDING_SET_DIR).join(JOURNAL_FILE),
        &UpdateJournal {
            state: JournalState::Applying,
            entries: vec![JournalEntry {
                restore_by_link: false,
                target: current.clone(),
                prepared: interrupted_prepared.clone(),
                backup: interrupted_backup.clone(),
                had_original: true,
                original_sha256: Some(sha256_bytes(b"server-1")),
                expected_sha256: sha256_file(&second).unwrap(),
            }],
        },
    )
    .unwrap();

    assert!(apply_server(&binary_name, &current).unwrap());
    assert_eq!(std::fs::read(&current).unwrap(), b"server-2");
    assert!(!interrupted_backup.exists());
    assert!(!interrupted_prepared.exists());
    assert!(unique_siblings(&current, ".meshy-dcc-backup").is_empty());
    assert!(unique_siblings(&current, ".meshy-dcc-new").is_empty());
    assert_eq!(std::fs::read(&backup).unwrap(), b"server-0");
    assert_eq!(committed_sets(&root).len(), 1);

    exit_image(&server_0);
    apply_server(&binary_name, &current).unwrap();
    assert!(!backup.exists());
    assert!(committed_sets(&root).is_empty());
}

/// A rolled-back backup that a process still runs is kept in a detached set:
/// the retry avoids its path, and a later apply removes it once released.
#[test]
fn rollback_keeps_a_backup_still_in_use_for_a_later_apply() {
    for backup_name in [
        "meshy-dcc-server.exe.meshy-dcc-backup",
        "meshy-dcc-server.exe.meshy-dcc-backup.1-1",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let current = write_fixture(&dir, "meshy-dcc-server.exe", b"server-1");
        let downloaded = write_fixture(&dir, "server-2.download", b"server-2");
        let binary_name = unique_name("rollback-in-use");
        let root = installation_root(&binary_name, &current);
        stage_server(&binary_name, &current, &downloaded);

        // The update stopped after installing the new server and before its
        // commit, while the old server still runs from the backup.
        let interrupted_backup = current.with_file_name(backup_name);
        std::fs::rename(&current, &interrupted_backup).unwrap();
        std::fs::copy(&downloaded, &current).unwrap();
        write_json_atomic(
            &root.join(PENDING_SET_DIR).join(JOURNAL_FILE),
            &UpdateJournal {
                state: JournalState::Applying,
                entries: vec![JournalEntry {
                    restore_by_link: false,
                    target: current.clone(),
                    prepared: current.with_file_name("meshy-dcc-server.exe.meshy-dcc-new"),
                    backup: interrupted_backup.clone(),
                    had_original: true,
                    original_sha256: Some(sha256_bytes(b"server-1")),
                    expected_sha256: sha256_file(&downloaded).unwrap(),
                }],
            },
        )
        .unwrap();
        let server_1 = run_image(&interrupted_backup);

        assert!(
            apply_server(&binary_name, &current).unwrap(),
            "{backup_name}"
        );
        assert_eq!(
            std::fs::read(&current).unwrap(),
            b"server-2",
            "{backup_name}"
        );
        assert_eq!(std::fs::read(&interrupted_backup).unwrap(), b"server-1");
        let kept: Vec<_> = committed_sets(&root)
            .iter()
            .flat_map(|set| {
                read_json::<UpdateJournal>(&set.join(JOURNAL_FILE))
                    .unwrap()
                    .entries
            })
            .map(|entry| entry.backup)
            .collect();
        assert!(kept.contains(&interrupted_backup), "{backup_name}");
        assert!(
            unique_siblings(&current, ".meshy-dcc-backup")
                .iter()
                .any(|path| path != &interrupted_backup),
            "{backup_name}: the retry took a unique backup"
        );

        exit_image(&server_1);
        apply_server(&binary_name, &current).unwrap();
        assert!(!interrupted_backup.exists(), "{backup_name}");
        assert!(unique_siblings(&current, ".meshy-dcc-backup").is_empty());
        assert!(committed_sets(&root).is_empty(), "{backup_name}");
    }
}

/// A failed backup step names the backup it was handling.
#[test]
fn stale_backup_failure_names_the_backup() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let current = write_fixture(&dir, "meshy-dcc-server.exe", b"server-0");
    let downloaded = write_fixture(&dir, "server-1.download", b"server-1");
    let binary_name = unique_name("stale-backup");
    stage_server(&binary_name, &current, &downloaded);
    let backup = write_fixture(&dir, "meshy-dcc-server.exe.meshy-dcc-backup", b"unrelated");

    let error = apply_server(&binary_name, &current)
        .unwrap_err()
        .to_string();
    assert!(error.contains("stale update backup"), "{error}");
    assert!(error.contains(&backup.display().to_string()), "{error}");
    assert_eq!(std::fs::read(&current).unwrap(), b"server-0");
    assert_eq!(std::fs::read(&backup).unwrap(), b"unrelated");
}

/// A binary that updates itself on Windows cannot delete its old image, which
/// is still running as the backup. The update is applied all the same, and the
/// next apply removes the backup once that process has ended.
#[cfg(windows)]
#[test]
fn self_update_succeeds_while_the_old_image_still_runs() {
    let temp = tempfile::tempdir().unwrap();
    let current = temp.path().join("meshy-dcc-server.exe");
    std::fs::copy(r"C:\Windows\System32\ping.exe", &current).unwrap();
    let mut running = std::process::Command::new(&current)
        .args(["-n", "60", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let downloaded = write_fixture(temp.path(), "server.download", b"new-server");
    let expected_sha256 = sha256_file(&downloaded).unwrap();
    let target = UpdateTarget::CurrentExecutable;
    let binary_name = unique_name("running-image");
    stage_update_set_for_build_with_timeout(
        &binary_name,
        &current,
        "1.0.0",
        &[UpdateSetSource {
            downloaded: &downloaded,
            target: &target,
            expected_sha256: &expected_sha256,
        }],
        UPDATE_LOCK_TIMEOUT,
    )
    .unwrap();
    let backup = current.with_file_name("meshy-dcc-server.exe.meshy-dcc-backup");

    let applied = apply_staged_update_set_for_build_with_timeout(
        &binary_name,
        &current,
        "1.0.0",
        UPDATE_LOCK_TIMEOUT,
    );
    assert!(
        applied.unwrap(),
        "the update applies and asks for a re-exec"
    );
    assert_eq!(std::fs::read(&current).unwrap(), b"new-server");
    assert!(
        backup.exists(),
        "the running old image cannot be deleted yet"
    );

    running.kill().unwrap();
    running.wait().unwrap();
    apply_staged_update_set_for_build_with_timeout(
        &binary_name,
        &current,
        "2.0.0",
        UPDATE_LOCK_TIMEOUT,
    )
    .unwrap();
    assert!(!backup.exists(), "a later apply removes the old image");
    let root = installation_root(&binary_name, &current);
    let leftovers: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(COMMITTED_SET_PREFIX)
        })
        .collect();
    assert!(leftovers.is_empty(), "the detached set is gone");
}

/// An apply stopped after it wrote a prepared copy, by a kill or by a failed
/// step, leaves no prepared copy behind once a later apply succeeds. This
/// holds while an earlier backup is still in use and each attempt takes a
/// fresh unique path, and that backup itself is never removed.
#[test]
fn interrupted_prepare_leaves_no_prepared_copy_after_retry() {
    for interrupt in [Interrupt::Kill, Interrupt::Fail] {
        for backup_held in [false, true] {
            let label = format!("{interrupt:?}, backup held: {backup_held}");
            let temp = tempfile::tempdir().unwrap();
            let dir = std::fs::canonicalize(temp.path()).unwrap();
            let current = write_fixture(&dir, "meshy-dcc-server.exe", b"server-0");
            let first = write_fixture(&dir, "server-1.download", b"server-1");
            let second = write_fixture(&dir, "server-2.download", b"server-2");
            let binary_name = unique_name("interrupted-prepare");
            let root = installation_root(&binary_name, &current);
            let prepared = current.with_file_name("meshy-dcc-server.exe.meshy-dcc-new");
            let backup = current.with_file_name("meshy-dcc-server.exe.meshy-dcc-backup");

            let server_0 = run_image(&current);
            if !backup_held {
                exit_image(&server_0);
            }
            stage_server(&binary_name, &current, &first);
            assert!(apply_server(&binary_name, &current).unwrap(), "{label}");
            assert_eq!(backup.exists(), backup_held, "{label}");

            stage_server(&binary_name, &current, &second);
            for _ in 0..2 {
                apply_server_interrupted(&binary_name, &current, interrupt);
                assert_eq!(std::fs::read(&current).unwrap(), b"server-1", "{label}");
                if interrupt == Interrupt::Fail {
                    assert!(!prepared.exists(), "{label}");
                    assert!(
                        unique_siblings(&current, ".meshy-dcc-new").is_empty(),
                        "{label}: a failed apply removes its prepared copy"
                    );
                }
            }

            assert!(apply_server(&binary_name, &current).unwrap(), "{label}");
            assert_eq!(std::fs::read(&current).unwrap(), b"server-2", "{label}");
            assert!(!prepared.exists(), "{label}");
            assert!(
                unique_siblings(&current, ".meshy-dcc-new").is_empty(),
                "{label}: an interrupted attempt left its prepared copy"
            );
            assert!(
                unique_siblings(&current, ".meshy-dcc-backup").is_empty(),
                "{label}"
            );
            if backup_held {
                assert_eq!(
                    std::fs::read(&backup).unwrap(),
                    b"server-0",
                    "{label}: a backup in use stays"
                );
                exit_image(&server_0);
                apply_server(&binary_name, &current).unwrap();
            }
            assert!(!backup.exists(), "{label}");
            assert!(committed_sets(&root).is_empty(), "{label}");
            std::fs::remove_dir_all(&root).unwrap();
        }
    }
}

/// A kill while the prepared copies are written leaves the targets untouched,
/// so recovery only removes the copies: a target replaced before the retry
/// neither blocks the next apply or clear nor gets removed.
#[test]
fn recovery_after_a_kill_while_preparing_keeps_a_replaced_target() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let current = write_fixture(&dir, "meshy-dcc-server.exe", b"server-1");
    let downloaded = write_fixture(&dir, "server-2.download", b"server-2");
    let binary_name = unique_name("kill-while-preparing");
    let root = installation_root(&binary_name, &current);
    let prepared = current.with_file_name("meshy-dcc-server.exe.meshy-dcc-new");

    stage_server(&binary_name, &current, &downloaded);
    apply_server_interrupted(&binary_name, &current, Interrupt::Kill);
    std::fs::write(&current, b"replaced").unwrap();

    let error = apply_server(&binary_name, &current).unwrap_err();
    assert!(error.to_string().contains("source changed"), "{error}");
    assert!(!prepared.exists());
    assert!(!root.join(PENDING_SET_DIR).join(JOURNAL_FILE).exists());
    clear_staged_binary_update_for(&binary_name, &current).unwrap();
    assert!(!root.join(PENDING_SET_DIR).exists());
    assert_eq!(std::fs::read(&current).unwrap(), b"replaced");
    assert!(unique_siblings(&current, ".meshy-dcc-backup").is_empty());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_pending_stage_is_seen_without_touching_it() {
    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join("meshy-dcc-server");
    let installation = staging.join("installations").join("fixture");
    std::fs::create_dir_all(&installation).unwrap();
    assert!(!stage_pending(&staging, Some(&installation)));

    std::fs::create_dir(installation.join(PENDING_SET_DIR)).unwrap();
    assert!(stage_pending(&staging, Some(&installation)));
    assert!(!stage_pending(&staging, None));

    std::fs::write(staging.join("pending.marker"), "pending").unwrap();
    assert!(stage_pending(&staging, None));
    assert!(installation.join(PENDING_SET_DIR).is_dir());
    assert!(staging.join("pending.marker").is_file());
}
