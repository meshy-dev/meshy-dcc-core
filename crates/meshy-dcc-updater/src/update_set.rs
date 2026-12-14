//! Crash-recoverable staged updates for a binary and its sibling runtimes.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fs4::{FileExt, TryLockError};
use serde::{Deserialize, Serialize};

use super::{UpdateError, sha256_bytes, sha256_file, staging_dir};

const PENDING_SET_DIR: &str = "pending-set";
const PREVIOUS_SET_DIR: &str = "pending-set.previous";
const COMMITTED_SET_PREFIX: &str = "pending-set.committed-";
const REJECTED_SET_PREFIX: &str = "pending-set.rejected-";
const MANIFEST_FILE: &str = "manifest.json";
const JOURNAL_FILE: &str = "journal.json";
const APPLIED_GENERATION_FILE: &str = "applied-generation.json";
const TRANSACTION_LOCK_FILE: &str = "transaction.lock";
const UPDATE_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const UPDATE_LOCK_BACKOFF: Duration = Duration::from_millis(10);

static PROCESS_INSTALLATION_LOCKS: OnceLock<(Mutex<HashSet<String>>, Condvar)> = OnceLock::new();

struct ProcessInstallationGuard {
    key: String,
}

impl Drop for ProcessInstallationGuard {
    fn drop(&mut self) {
        let (locks, wake) = process_installation_locks();
        let mut held = locks.lock().unwrap_or_else(|error| error.into_inner());
        held.remove(&self.key);
        wake.notify_all();
    }
}

struct InstallationLock {
    file: File,
    _process: ProcessInstallationGuard,
}

impl Drop for InstallationLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

/// Installation target for one member of a staged update set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpdateTarget {
    /// Replace the executable that staged the update.
    CurrentExecutable,
    /// Replace one exact file beside the current executable.
    Sibling { file_name: String },
}

/// One already-downloaded and checksummed member of an update set.
#[derive(Debug, Clone, Copy)]
pub struct UpdateSetSource<'a> {
    pub downloaded: &'a Path,
    pub target: &'a UpdateTarget,
    pub expected_sha256: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UpdateSetManifest {
    format_version: u8,
    bound_executable: PathBuf,
    source_build_version: String,
    source_server_sha256: String,
    components: Vec<StagedComponent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppliedGeneration {
    format_version: u8,
    bound_executable: PathBuf,
    source_build_version: String,
    source_server_sha256: String,
    target_server_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StagedComponent {
    staged_file: String,
    target: UpdateTarget,
    sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum JournalState {
    /// The prepared copies are being written; no target has moved yet.
    Preparing,
    Applying,
    Committed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UpdateJournal {
    state: JournalState,
    entries: Vec<JournalEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalEntry {
    target: PathBuf,
    prepared: PathBuf,
    backup: PathBuf,
    had_original: bool,
    original_sha256: Option<String>,
    expected_sha256: String,
    // Both names of a hard-linked CLI must still share one file on rollback.
    #[serde(default)]
    restore_by_link: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateSetPolicy {
    Any,
    CurrentExecutableOnly,
}

/// Stage one verified binary update bound to the current executable.
pub fn stage_verified_binary_update(
    binary_name: &str,
    downloaded: &Path,
    expected_sha256: &str,
) -> Result<(), UpdateError> {
    let current_exe = std::env::current_exe().map_err(|_| UpdateError::NoExePath)?;
    stage_verified_binary_update_for(binary_name, &current_exe, downloaded, expected_sha256)
}

/// Stage one verified binary update for an explicit executable path.
#[doc(hidden)]
pub fn stage_verified_binary_update_for(
    binary_name: &str,
    current_exe: &Path,
    downloaded: &Path,
    expected_sha256: &str,
) -> Result<(), UpdateError> {
    stage_verified_binary_update_for_build(
        binary_name,
        current_exe,
        env!("CARGO_PKG_VERSION"),
        downloaded,
        expected_sha256,
    )
}

/// Stage one verified binary update for an explicit executable path, recording
/// `source_build_version` as the installed build version of `current_exe`.
#[doc(hidden)]
pub fn stage_verified_binary_update_for_build(
    binary_name: &str,
    current_exe: &Path,
    source_build_version: &str,
    downloaded: &Path,
    expected_sha256: &str,
) -> Result<(), UpdateError> {
    let target = UpdateTarget::CurrentExecutable;
    stage_update_set_for_build_with_timeout(
        binary_name,
        current_exe,
        source_build_version,
        &[UpdateSetSource {
            downloaded,
            target: &target,
            expected_sha256,
        }],
        UPDATE_LOCK_TIMEOUT,
    )
}

/// Stage a complete update set and bind it to this executable installation.
pub fn stage_update_set(
    binary_name: &str,
    sources: &[UpdateSetSource<'_>],
) -> Result<(), UpdateError> {
    let current_exe = std::env::current_exe().map_err(|_| UpdateError::NoExePath)?;
    stage_update_set_for(binary_name, &current_exe, sources)
}

/// Stage a complete update set for an explicit executable path.
///
/// This is public for deterministic installer and regression testing. Normal
/// binaries should call [`stage_update_set`].
#[doc(hidden)]
pub fn stage_update_set_for(
    binary_name: &str,
    current_exe: &Path,
    sources: &[UpdateSetSource<'_>],
) -> Result<(), UpdateError> {
    stage_update_set_for_with_timeout(binary_name, current_exe, sources, UPDATE_LOCK_TIMEOUT)
}

fn stage_update_set_for_with_timeout(
    binary_name: &str,
    current_exe: &Path,
    sources: &[UpdateSetSource<'_>],
    lock_timeout: Duration,
) -> Result<(), UpdateError> {
    stage_update_set_for_build_with_timeout(
        binary_name,
        current_exe,
        env!("CARGO_PKG_VERSION"),
        sources,
        lock_timeout,
    )
}

fn stage_update_set_for_build_with_timeout(
    binary_name: &str,
    current_exe: &Path,
    source_build_version: &str,
    sources: &[UpdateSetSource<'_>],
    lock_timeout: Duration,
) -> Result<(), UpdateError> {
    let bound_executable = canonical_existing(current_exe)?;
    let root = installation_staging_dir(binary_name, &bound_executable)?;
    let _lock = acquire_installation_lock(&root, &bound_executable, lock_timeout)?;
    recover_stage_swap(&root)?;
    cleanup_committed_sets(&root)?;

    let pending = root.join(PENDING_SET_DIR);
    if pending.join(JOURNAL_FILE).exists() {
        return Err(UpdateError::Stage(
            "recover the pending update transaction before staging another set".into(),
        ));
    }

    if sources.is_empty() {
        return Err(UpdateError::Stage("update set must not be empty".into()));
    }
    let mut targets = HashSet::new();
    let mut has_current_executable = false;
    for source in sources {
        validate_target(source.target)?;
        let target_key = target_key(source.target);
        if !targets.insert(target_key) {
            return Err(UpdateError::Stage(
                "update set contains duplicate installation targets".into(),
            ));
        }
        has_current_executable |= matches!(source.target, UpdateTarget::CurrentExecutable);
        validate_expected_sha(source.expected_sha256)?;
        if !source.downloaded.is_file() {
            return Err(UpdateError::Stage(format!(
                "update component is missing: {}",
                source.downloaded.display()
            )));
        }
        let actual = sha256_file(source.downloaded)?;
        if !actual.eq_ignore_ascii_case(source.expected_sha256) {
            return Err(UpdateError::ChecksumMismatch {
                expected: source.expected_sha256.to_ascii_lowercase(),
                actual,
            });
        }
    }
    if !has_current_executable {
        return Err(UpdateError::Stage(
            "update set must include the current executable".into(),
        ));
    }
    if source_build_version.is_empty() || source_build_version.len() > 128 {
        return Err(UpdateError::Stage(
            "source build version must contain 1 to 128 characters".into(),
        ));
    }
    let source_server_sha256 = sha256_file(&bound_executable)?;

    let nonce = unique_nonce()?;
    let temp_dir = root.join(format!("{PENDING_SET_DIR}.{nonce}.tmp"));
    std::fs::create_dir(&temp_dir)?;

    let stage_result = (|| {
        let mut components = Vec::with_capacity(sources.len());
        for (index, source) in sources.iter().enumerate() {
            let staged_file = format!("component-{index}.bin");
            let staged_path = temp_dir.join(&staged_file);
            std::fs::copy(source.downloaded, &staged_path)?;
            let actual = sha256_file(&staged_path)?;
            if !actual.eq_ignore_ascii_case(source.expected_sha256) {
                return Err(UpdateError::ChecksumMismatch {
                    expected: source.expected_sha256.to_ascii_lowercase(),
                    actual,
                });
            }
            components.push(StagedComponent {
                staged_file,
                target: source.target.clone(),
                sha256: actual,
            });
        }
        let manifest = UpdateSetManifest {
            format_version: 2,
            bound_executable,
            source_build_version: source_build_version.to_owned(),
            source_server_sha256,
            components,
        };
        write_json_atomic(&temp_dir.join(MANIFEST_FILE), &manifest)?;
        Ok::<(), UpdateError>(())
    })();
    if let Err(error) = stage_result {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(error);
    }

    let previous = root.join(PREVIOUS_SET_DIR);
    if pending.exists() {
        std::fs::rename(&pending, &previous)?;
    }
    if let Err(error) = std::fs::rename(&temp_dir, &pending) {
        if previous.exists() {
            let _ = std::fs::rename(&previous, &pending);
        }
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(error.into());
    }
    if previous.exists() {
        std::fs::remove_dir_all(previous)?;
    }
    tracing::info!(path = %pending.display(), "complete update set staged");
    Ok(())
}

/// Apply a complete staged update set to this executable installation.
pub fn apply_staged_update_set(binary_name: &str) -> Result<bool, UpdateError> {
    let current_exe = std::env::current_exe().map_err(|_| UpdateError::NoExePath)?;
    apply_staged_update_set_for(binary_name, &current_exe)
}

/// Apply one staged binary update bound to the current executable.
pub fn apply_staged_binary_update(binary_name: &str) -> Result<bool, UpdateError> {
    let current_exe = std::env::current_exe().map_err(|_| UpdateError::NoExePath)?;
    apply_staged_binary_update_for(binary_name, &current_exe)
}

/// Apply one staged binary update for an explicit executable path.
#[doc(hidden)]
pub fn apply_staged_binary_update_for(
    binary_name: &str,
    current_exe: &Path,
) -> Result<bool, UpdateError> {
    apply_staged_binary_update_for_build(binary_name, current_exe, env!("CARGO_PKG_VERSION"))
}

/// Apply one staged binary update for an explicit executable path assuming the
/// running executable is `current_build_version`.
#[doc(hidden)]
pub fn apply_staged_binary_update_for_build(
    binary_name: &str,
    current_exe: &Path,
    current_build_version: &str,
) -> Result<bool, UpdateError> {
    apply_staged_update_set_for_build_with_policy(
        binary_name,
        current_exe,
        current_build_version,
        UPDATE_LOCK_TIMEOUT,
        UpdateSetPolicy::CurrentExecutableOnly,
    )
}

/// Whether a staged update for `binary_name` waits for the executable at
/// `executable`: a signed update set staged for that installation, or a legacy
/// stage its next start-up quarantines. Only reads.
#[must_use]
pub fn staged_update_pending(binary_name: &str, executable: &Path) -> bool {
    let Ok(legacy) = staging_dir(binary_name) else {
        return false;
    };
    let installation = recovery_target(binary_name, executable)
        .ok()
        .and_then(|executable| installation_staging_dir(binary_name, &executable).ok());
    stage_pending(&legacy, installation.as_deref())
}

fn stage_pending(staging: &Path, installation: Option<&Path>) -> bool {
    ["pending.marker", "pending.bin"]
        .iter()
        .any(|name| staging.join(name).exists())
        || installation.is_some_and(|root| root.join(PENDING_SET_DIR).is_dir())
}

/// Clear one staged binary update bound to the current executable.
pub fn clear_staged_binary_update(binary_name: &str) -> Result<(), UpdateError> {
    let current_exe = std::env::current_exe().map_err(|_| UpdateError::NoExePath)?;
    clear_staged_binary_update_for(binary_name, &current_exe)
}

/// Clear one staged binary update for an explicit executable path.
#[doc(hidden)]
pub fn clear_staged_binary_update_for(
    binary_name: &str,
    current_exe: &Path,
) -> Result<(), UpdateError> {
    let current_exe = recovery_target(binary_name, current_exe)?;
    let root = installation_staging_dir(binary_name, &current_exe)?;
    let _lock = acquire_installation_lock(&root, &current_exe, UPDATE_LOCK_TIMEOUT)?;
    recover_stage_swap(&root)?;
    cleanup_committed_sets(&root)?;

    let pending = root.join(PENDING_SET_DIR);
    if !pending.exists() {
        return Ok(());
    }
    if !pending.is_dir() {
        return Err(UpdateError::Stage(format!(
            "pending binary update is not a directory: {}",
            pending.display()
        )));
    }
    let manifest: UpdateSetManifest = read_json(&pending.join(MANIFEST_FILE))?;
    validate_single_binary_manifest(&manifest, &current_exe)?;

    let journal_path = pending.join(JOURNAL_FILE);
    if journal_path.is_file() {
        let journal: UpdateJournal = read_json(&journal_path)?;
        if journal.state == JournalState::Committed {
            persist_applied_generation(&root, &manifest)?;
            finish_committed(&pending, &journal)?;
            return Ok(());
        }
        rollback(&journal)?;
        cleanup_rolled_back(&root, &journal)?;
        std::fs::remove_file(&journal_path)?;
    }
    std::fs::remove_dir_all(pending)?;
    Ok(())
}

/// Apply a complete staged update set to an explicit executable path.
#[doc(hidden)]
pub fn apply_staged_update_set_for(
    binary_name: &str,
    current_exe: &Path,
) -> Result<bool, UpdateError> {
    apply_staged_update_set_for_with_timeout(binary_name, current_exe, UPDATE_LOCK_TIMEOUT)
}

fn apply_staged_update_set_for_with_timeout(
    binary_name: &str,
    current_exe: &Path,
    lock_timeout: Duration,
) -> Result<bool, UpdateError> {
    apply_staged_update_set_for_build_with_timeout(
        binary_name,
        current_exe,
        env!("CARGO_PKG_VERSION"),
        lock_timeout,
    )
}

fn apply_staged_update_set_for_build_with_timeout(
    binary_name: &str,
    current_exe: &Path,
    current_build_version: &str,
    lock_timeout: Duration,
) -> Result<bool, UpdateError> {
    apply_staged_update_set_for_build_with_policy(
        binary_name,
        current_exe,
        current_build_version,
        lock_timeout,
        UpdateSetPolicy::Any,
    )
}

fn apply_staged_update_set_for_build_with_policy(
    binary_name: &str,
    current_exe: &Path,
    current_build_version: &str,
    lock_timeout: Duration,
    policy: UpdateSetPolicy,
) -> Result<bool, UpdateError> {
    let current_exe = recovery_target(binary_name, current_exe)?;
    let root = installation_staging_dir(binary_name, &current_exe)?;
    let _lock = acquire_installation_lock(&root, &current_exe, lock_timeout)?;
    recover_stage_swap(&root)?;
    let mut retained_paths = cleanup_committed_sets(&root)?;

    let pending = root.join(PENDING_SET_DIR);
    if !pending.is_dir() {
        return applied_generation_requires_reexec(&root, &current_exe, current_build_version);
    }
    let manifest: UpdateSetManifest = match read_json(&pending.join(MANIFEST_FILE)) {
        Ok(manifest) => manifest,
        Err(error)
            if policy == UpdateSetPolicy::CurrentExecutableOnly
                && is_rejectable_manifest_read_error(&error) =>
        {
            return reject_pending_set(&root, &pending, error);
        }
        Err(error) => return Err(error),
    };
    if let Err(error) = validate_manifest_shape(&manifest) {
        return reject_or_return(policy, &root, &pending, error);
    }
    if policy == UpdateSetPolicy::CurrentExecutableOnly {
        if let Err(error) = validate_single_binary_manifest(&manifest, &current_exe) {
            return reject_pending_set(&root, &pending, error);
        }
    } else if !paths_equal(&current_exe, &manifest.bound_executable) {
        return Err(UpdateError::Stage(format!(
            "staged update belongs to a different executable: {}",
            manifest.bound_executable.display()
        )));
    }
    if super::is_newer_version(&manifest.source_build_version, current_build_version) {
        if applied_generation_requires_reexec(&root, &current_exe, current_build_version)? {
            return Ok(true);
        }
        return Err(UpdateError::Stage(format!(
            "staged update source build {} is newer than running build {current_build_version}",
            manifest.source_build_version
        )));
    }

    let journal_path = pending.join(JOURNAL_FILE);
    if journal_path.is_file() {
        let mut journal: UpdateJournal = read_json(&journal_path)?;
        if finish_linked_cli(&journal, &manifest)? {
            journal.state = JournalState::Committed;
            write_json_atomic(&journal_path, &journal)?;
        }
        if journal.state == JournalState::Committed {
            persist_applied_generation(&root, &manifest)?;
            finish_committed(&pending, &journal)?;
            return applied_generation_requires_reexec(&root, &current_exe, current_build_version);
        }
        rollback(&journal)?;
        if cleanup_rolled_back(&root, &journal)? {
            retain_paths(&journal, &mut retained_paths);
        }
        std::fs::remove_file(&journal_path)?;
    }

    let actual_source_sha = sha256_file(&current_exe)?;
    if !actual_source_sha.eq_ignore_ascii_case(&manifest.source_server_sha256) {
        return reject_or_return(
            policy,
            &root,
            &pending,
            UpdateError::Stage(format!(
                "staged update source changed: expected {}, got {actual_source_sha}",
                manifest.source_server_sha256
            )),
        );
    }

    let install_dir = current_exe
        .parent()
        .ok_or_else(|| UpdateError::Stage("current executable has no parent directory".into()))?;
    let mut entries = Vec::with_capacity(manifest.components.len());
    let mut copies = Vec::with_capacity(manifest.components.len());
    let mut seen_targets = HashSet::new();
    for component in &manifest.components {
        let source = pending.join(&component.staged_file);
        if !source.is_file() {
            return reject_or_return(
                policy,
                &root,
                &pending,
                UpdateError::Stage(format!(
                    "staged update component is missing: {}",
                    source.display()
                )),
            );
        }
        let actual = sha256_file(&source)?;
        if !actual.eq_ignore_ascii_case(&component.sha256) {
            return reject_or_return(
                policy,
                &root,
                &pending,
                UpdateError::ChecksumMismatch {
                    expected: component.sha256.clone(),
                    actual,
                },
            );
        }
        let target = match &component.target {
            UpdateTarget::CurrentExecutable => current_exe.clone(),
            UpdateTarget::Sibling { file_name } => install_dir.join(file_name),
        };
        if !seen_targets.insert(path_key(&target)) {
            return reject_or_return(
                policy,
                &root,
                &pending,
                UpdateError::Stage("staged update contains duplicate resolved targets".into()),
            );
        }
        let file_name = target
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| UpdateError::Stage("update target has no filename".into()))?;
        let (prepared, backup) = transaction_paths(&target, file_name, &retained_paths)?;
        let had_original = ensure_reserved_file_path(&target, "update target")?;
        let original_sha256 = had_original.then(|| sha256_file(&target)).transpose()?;
        ensure_reserved_file_path(&prepared, "prepared update path")?;
        copies.push((source, prepared.clone(), component.sha256.clone()));
        entries.push(JournalEntry {
            target,
            prepared,
            backup,
            restore_by_link: false,
            // Persist the pre-transaction state before the first rename. If
            // the process exits after the initial journal write, recovery
            // must not mistake an untouched original for a newly installed
            // file and delete it.
            had_original,
            original_sha256,
            expected_sha256: component.sha256.clone(),
        });
    }
    entries.sort_by_key(|entry| paths_equal(&entry.target, &current_exe));
    let link = plan_server_link(&mut entries, &current_exe, &retained_paths)?;

    // The journal names every prepared copy before it is written, so a run
    // that stops while preparing leaves nothing that recovery cannot find:
    // with a unique path, a retry would not reuse the copy.
    let mut journal = UpdateJournal {
        state: JournalState::Preparing,
        entries,
    };
    write_json_atomic(&journal_path, &journal)?;
    let mut result = prepare_copies(&copies).and_then(|()| {
        if let Some((primary, alias)) = link {
            std::fs::hard_link(primary, alias)?;
        }
        Ok(())
    });
    if result.is_ok() {
        journal.state = JournalState::Applying;
        result = write_json_atomic(&journal_path, &journal).and_then(|()| apply_entries(&journal));
    }
    if let Err(error) = result {
        if let Err(rollback_error) = rollback(&journal) {
            return Err(UpdateError::Stage(format!(
                "update failed ({error}); rollback also failed ({rollback_error})"
            )));
        }
        cleanup_rolled_back(&root, &journal)?;
        std::fs::remove_file(&journal_path)?;
        return Err(error);
    }
    journal.state = JournalState::Committed;
    write_json_atomic(&journal_path, &journal)?;
    persist_applied_generation(&root, &manifest)?;
    finish_committed(&pending, &journal)?;
    tracing::info!(path = %current_exe.display(), "staged update set applied successfully");
    applied_generation_requires_reexec(&root, &current_exe, current_build_version)
}

/// Install one verified runtime beside the current executable.
///
/// This is used to reconcile a missing or stale UI Control host after the
/// first raw-server upgrade from an updater that predates update sets.
pub fn install_verified_sibling(
    binary_name: &str,
    current_exe: &Path,
    downloaded: &Path,
    sibling_file_name: &str,
    expected_sha256: &str,
) -> Result<(), UpdateError> {
    install_verified_sibling_with_timeout(
        binary_name,
        current_exe,
        downloaded,
        sibling_file_name,
        expected_sha256,
        UPDATE_LOCK_TIMEOUT,
    )
}

fn install_verified_sibling_with_timeout(
    binary_name: &str,
    current_exe: &Path,
    downloaded: &Path,
    sibling_file_name: &str,
    expected_sha256: &str,
    lock_timeout: Duration,
) -> Result<(), UpdateError> {
    validate_sibling_name(sibling_file_name)?;
    validate_expected_sha(expected_sha256)?;
    let current_exe = canonical_existing(current_exe)?;
    let root = installation_staging_dir(binary_name, &current_exe)?;
    let _lock = acquire_installation_lock(&root, &current_exe, lock_timeout)?;
    cleanup_committed_sets(&root)?;

    let actual = sha256_file(downloaded)?;
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(UpdateError::ChecksumMismatch {
            expected: expected_sha256.to_ascii_lowercase(),
            actual,
        });
    }
    let target = current_exe
        .parent()
        .ok_or_else(|| UpdateError::Stage("current executable has no parent directory".into()))?
        .join(sibling_file_name);
    let prepared = target.with_file_name(format!("{sibling_file_name}.meshy-dcc-new"));
    let backup = target.with_file_name(format!("{sibling_file_name}.meshy-dcc-backup"));

    if backup.exists() && !target.exists() {
        std::fs::rename(&backup, &target)?;
    }
    let _ = std::fs::remove_file(&prepared);
    std::fs::copy(downloaded, &prepared)?;
    let prepared_sha = sha256_file(&prepared)?;
    if !prepared_sha.eq_ignore_ascii_case(expected_sha256) {
        let _ = std::fs::remove_file(&prepared);
        return Err(UpdateError::ChecksumMismatch {
            expected: expected_sha256.to_ascii_lowercase(),
            actual: prepared_sha,
        });
    }
    let _ = std::fs::remove_file(&backup);
    let had_original = target.exists();
    if had_original {
        std::fs::rename(&target, &backup)?;
    }
    if let Err(error) = std::fs::rename(&prepared, &target) {
        if had_original {
            let _ = std::fs::rename(&backup, &target);
        }
        let _ = std::fs::remove_file(&prepared);
        return Err(error.into());
    }
    let installed_sha = sha256_file(&target)?;
    if !installed_sha.eq_ignore_ascii_case(expected_sha256) {
        let _ = std::fs::remove_file(&target);
        if had_original {
            let _ = std::fs::rename(&backup, &target);
        }
        return Err(UpdateError::ChecksumMismatch {
            expected: expected_sha256.to_ascii_lowercase(),
            actual: installed_sha,
        });
    }
    let _ = std::fs::remove_file(backup);
    Ok(())
}

/// Write the prepared copy of each component: (source, prepared, digest).
fn prepare_copies(copies: &[(PathBuf, PathBuf, String)]) -> Result<(), UpdateError> {
    for (source, prepared, expected_sha256) in copies {
        prepare_verified_copy(source, prepared, "prepared update path", expected_sha256)?;
        #[cfg(test)]
        tests::interrupt_after_prepare()?;
    }
    Ok(())
}

fn apply_entries(journal: &UpdateJournal) -> Result<(), UpdateError> {
    for index in 0..journal.entries.len() {
        let target = journal.entries[index].target.clone();
        let prepared = journal.entries[index].prepared.clone();
        let backup = journal.entries[index].backup.clone();
        let expected_sha256 = journal.entries[index].expected_sha256.clone();
        validate_expected_sha(&expected_sha256)?;
        if ensure_reserved_file_path(&backup, "update backup path")? {
            let original_sha256 = journal.entries[index]
                .original_sha256
                .as_deref()
                .ok_or_else(|| {
                    UpdateError::Stage(format!(
                        "unexpected backup without an original digest: {}",
                        backup.display()
                    ))
                })?;
            backup_step(
                "stale update backup",
                &backup,
                require_file_hash(&backup, original_sha256, "stale update backup"),
            )?;
            require_file_hash(&target, original_sha256, "restored update target")?;
            backup_step(
                "could not remove the stale update backup",
                &backup,
                std::fs::remove_file(&backup),
            )?;
        }
        if journal.entries[index].had_original {
            let original_sha256 = journal.entries[index]
                .original_sha256
                .as_deref()
                .ok_or_else(|| {
                    UpdateError::Stage(format!(
                        "update target has no recorded original digest: {}",
                        target.display()
                    ))
                })?;
            require_file_hash(&target, original_sha256, "update target")?;
            backup_step(
                "could not move the update target to its backup",
                &backup,
                std::fs::rename(&target, &backup),
            )?;
        } else if ensure_reserved_file_path(&target, "new update target")? {
            return Err(UpdateError::Stage(format!(
                "new update target appeared during the transaction: {}",
                target.display()
            )));
        }
        require_file_hash(&prepared, &expected_sha256, "prepared update component")?;
        std::fs::rename(&prepared, &target)?;
        require_file_hash(&target, &expected_sha256, "installed update component")?;
    }
    Ok(())
}

fn rollback(journal: &UpdateJournal) -> Result<(), UpdateError> {
    if journal.state == JournalState::Preparing {
        // No target or backup has moved: only the copies are this
        // transaction's, whatever has happened to the targets since.
        for entry in &journal.entries {
            remove_reserved_file(&entry.prepared, "interrupted prepared path")?;
        }
        return Ok(());
    }
    let mut first_error = None;
    for entry in journal.entries.iter().rev() {
        if let Err(error) = rollback_entry(entry)
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(())
}

fn rollback_entry(entry: &JournalEntry) -> Result<(), UpdateError> {
    validate_expected_sha(&entry.expected_sha256)?;
    if entry.had_original {
        let original_sha256 = entry.original_sha256.as_deref().ok_or_else(|| {
            UpdateError::Stage(format!(
                "cannot roll back update without the original digest: {}",
                entry.target.display()
            ))
        })?;
        validate_expected_sha(original_sha256)?;
        let target_is_file = ensure_reserved_file_path(&entry.target, "rollback update target")?;

        if target_is_file && sha256_file(&entry.target)?.eq_ignore_ascii_case(original_sha256) {
            if ensure_reserved_file_path(&entry.backup, "update backup")? {
                require_file_hash(&entry.backup, original_sha256, "update backup")?;
            }
            remove_reserved_file(&entry.prepared, "rollback prepared path")?;
            return Ok(());
        }
        require_file_hash(&entry.backup, original_sha256, "update backup")?;
        if target_is_file {
            require_file_hash(
                &entry.target,
                &entry.expected_sha256,
                "installed update component",
            )?;
        }
        if entry.restore_by_link {
            remove_reserved_file(&entry.prepared, "rollback prepared link")?;
            std::fs::hard_link(&entry.backup, &entry.prepared)?;
        } else {
            prepare_verified_copy(
                &entry.backup,
                &entry.prepared,
                "rollback prepared path",
                original_sha256,
            )?;
        }
        if target_is_file {
            std::fs::remove_file(&entry.target)?;
        }
        std::fs::rename(&entry.prepared, &entry.target)?;
        require_file_hash(&entry.target, original_sha256, "restored update target")?;
    } else {
        if entry.original_sha256.is_some()
            || ensure_reserved_file_path(&entry.backup, "unexpected update backup")?
        {
            return Err(UpdateError::Stage(format!(
                "cannot roll back a new target with an unexpected backup: {}",
                entry.backup.display()
            )));
        }
        if ensure_reserved_file_path(&entry.target, "new update target")? {
            require_file_hash(&entry.target, &entry.expected_sha256, "new update target")?;
            std::fs::remove_file(&entry.target)?;
        }
        if ensure_reserved_file_path(&entry.prepared, "rollback prepared path")? {
            remove_reserved_file(&entry.prepared, "rollback prepared path")?;
        }
    }
    Ok(())
}

/// The prepared and backup paths for one target of a new transaction.
///
/// A committed set whose backup is still in use keeps all its paths: on
/// Windows a process of the previous update can still run its old image from
/// the standard backup. A consecutive update must not reuse those paths, so it
/// takes a unique suffix instead, and the kept set cleans up its own files
/// once the image is released.
fn transaction_paths(
    target: &Path,
    file_name: &str,
    retained_paths: &HashSet<String>,
) -> Result<(PathBuf, PathBuf), UpdateError> {
    let prepared = target.with_file_name(format!("{file_name}.meshy-dcc-new"));
    let backup = target.with_file_name(format!("{file_name}.meshy-dcc-backup"));
    if !retained_paths.contains(&path_key(&prepared))
        && !retained_paths.contains(&path_key(&backup))
    {
        return Ok((prepared, backup));
    }
    let nonce = unique_nonce()?;
    let prepared = target.with_file_name(format!("{file_name}.meshy-dcc-new.{nonce}"));
    let backup = target.with_file_name(format!("{file_name}.meshy-dcc-backup.{nonce}"));
    for path in [&prepared, &backup] {
        if std::fs::symlink_metadata(path).is_ok() {
            return Err(UpdateError::Stage(format!(
                "unique update path already exists: {}",
                path.display()
            )));
        }
    }
    tracing::info!(
        backup = %backup.display(),
        "an earlier update still holds the standard backup; using a unique backup path"
    );
    Ok((prepared, backup))
}

/// Name the step and the backup in a failed backup operation; a bare OS error
/// or digest mismatch does not say which file the transaction was handling.
fn backup_step<T, E: Into<UpdateError>>(
    step: &str,
    backup: &Path,
    result: Result<T, E>,
) -> Result<T, UpdateError> {
    result.map_err(|error| match error.into() {
        error @ UpdateError::Stage(_) => error,
        error => UpdateError::Stage(format!("{step} ({}): {error}", backup.display())),
    })
}

fn prepare_verified_copy(
    source: &Path,
    target: &Path,
    label: &str,
    expected_sha256: &str,
) -> Result<(), UpdateError> {
    ensure_reserved_file_path(target, label)?;
    std::fs::copy(source, target)?;
    require_file_hash(target, expected_sha256, label)
}

fn remove_reserved_file(path: &Path, label: &str) -> Result<(), UpdateError> {
    if ensure_reserved_file_path(path, label)? {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

fn ensure_reserved_file_path(path: &Path, label: &str) -> Result<bool, UpdateError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(true),
        Ok(_) => Err(UpdateError::Stage(format!(
            "{label} is not a regular file: {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn remove_known_file(
    path: &Path,
    label: &str,
    expected_sha256: &str,
    alternate_sha256: Option<&str>,
) -> Result<(), UpdateError> {
    if !ensure_reserved_file_path(path, label)? {
        return Ok(());
    }
    let digest = sha256_file(path)?;
    if !digest.eq_ignore_ascii_case(expected_sha256)
        && !alternate_sha256.is_some_and(|value| digest.eq_ignore_ascii_case(value))
    {
        return Err(UpdateError::Stage(format!(
            "refusing to remove an unrecognized {label}: {}",
            path.display()
        )));
    }
    std::fs::remove_file(path)?;
    Ok(())
}

fn require_file_hash(path: &Path, expected: &str, label: &str) -> Result<(), UpdateError> {
    if !ensure_reserved_file_path(path, label)? {
        return Err(UpdateError::Stage(format!(
            "{label} is missing or not a regular file: {}",
            path.display()
        )));
    }
    let actual = sha256_file(path)?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(UpdateError::ChecksumMismatch {
            expected: expected.to_ascii_lowercase(),
            actual,
        });
    }
    Ok(())
}

fn finish_committed(pending: &Path, journal: &UpdateJournal) -> Result<(), UpdateError> {
    let root = pending
        .parent()
        .ok_or_else(|| UpdateError::Stage("pending update has no parent directory".into()))?;
    let detached = root.join(format!("{COMMITTED_SET_PREFIX}{}", unique_nonce()?));
    std::fs::rename(pending, &detached)?;
    if cleanup_committed_entries(journal)? {
        std::fs::remove_dir_all(detached)?;
    }
    Ok(())
}

/// Remove what a committed set left beside its targets. Returns `false` when
/// a backup is still in use: Windows refuses to delete the image of a running
/// process, which is the old executable when a binary updates itself. The
/// detached set is then kept, and a later apply removes the backup.
fn cleanup_committed_entries(journal: &UpdateJournal) -> Result<bool, UpdateError> {
    let mut removed_all = true;
    for entry in &journal.entries {
        remove_known_file(
            &entry.prepared,
            "transaction prepared file",
            &entry.expected_sha256,
            entry.original_sha256.as_deref(),
        )?;
        if ensure_reserved_file_path(&entry.backup, "transaction backup")? {
            let original_sha256 = entry.original_sha256.as_deref().ok_or_else(|| {
                UpdateError::Stage(format!(
                    "unexpected backup for a newly created update target: {}",
                    entry.backup.display()
                ))
            })?;
            removed_all &= remove_committed_backup(&entry.backup, original_sha256)?;
        }
    }
    Ok(removed_all)
}

/// Remove one committed backup. Returns `false` while it is still in use.
fn remove_committed_backup(backup: &Path, original_sha256: &str) -> Result<bool, UpdateError> {
    // macOS and Linux delete a running image, so tests mark the backups that
    // a process still runs.
    #[cfg(test)]
    if tests::image_still_runs(backup) {
        return Ok(false);
    }
    match remove_known_file(backup, "transaction backup", original_sha256, None) {
        Ok(()) => Ok(true),
        Err(UpdateError::Io(error)) if cfg!(windows) && is_in_use(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Windows: a running image (access denied) or a file open without delete
/// sharing (sharing violation).
fn is_in_use(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32))
}

/// Clean up detached committed sets. Returns the prepared and backup paths,
/// keyed by [`path_key`], of the sets that stay because a backup is in use.
fn cleanup_committed_sets(root: &Path) -> Result<HashSet<String>, UpdateError> {
    let mut retained_paths = HashSet::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let is_committed_set = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(COMMITTED_SET_PREFIX));
        if !is_committed_set || !path.is_dir() {
            continue;
        }
        let journal: UpdateJournal = read_json(&path.join(JOURNAL_FILE))?;
        if journal.state != JournalState::Committed {
            return Err(UpdateError::Stage(format!(
                "detached update set is not committed: {}",
                path.display()
            )));
        }
        if cleanup_committed_entries(&journal)? {
            std::fs::remove_dir_all(path)?;
        } else {
            retain_paths(&journal, &mut retained_paths);
        }
    }
    Ok(retained_paths)
}

fn retain_paths(journal: &UpdateJournal, retained_paths: &mut HashSet<String>) {
    for entry in &journal.entries {
        retained_paths.insert(path_key(&entry.prepared));
        retained_paths.insert(path_key(&entry.backup));
    }
}

/// Remove what a rolled-back transaction left beside its targets. A backup
/// that is still in use stays: it is recorded in a detached set, as after a
/// commit, so a later apply removes it and new transactions avoid its paths.
/// Returns whether such a set was kept. Callers remove the rolled-back
/// journal only afterwards, so the backup is always recorded somewhere.
fn cleanup_rolled_back(root: &Path, journal: &UpdateJournal) -> Result<bool, UpdateError> {
    // A transaction stopped while preparing owns no backup yet.
    if journal.state == JournalState::Preparing || cleanup_committed_entries(journal)? {
        return Ok(false);
    }
    let nonce = unique_nonce()?;
    let temp_dir = root.join(format!("{PENDING_SET_DIR}.{nonce}.tmp"));
    std::fs::create_dir(&temp_dir)?;
    let kept = UpdateJournal {
        state: JournalState::Committed,
        entries: journal.entries.clone(),
    };
    let detached = root.join(format!("{COMMITTED_SET_PREFIX}{nonce}"));
    let result = write_json_atomic(&temp_dir.join(JOURNAL_FILE), &kept)
        .and_then(|()| Ok(std::fs::rename(&temp_dir, detached)?));
    if let Err(error) = result {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(error);
    }
    Ok(true)
}

fn recover_stage_swap(root: &Path) -> Result<(), UpdateError> {
    let previous = root.join(PREVIOUS_SET_DIR);
    if !previous.exists() {
        return Ok(());
    }
    if !previous.is_dir() {
        return Err(UpdateError::Stage(format!(
            "previous staged update is not a directory: {}",
            previous.display()
        )));
    }
    let pending = root.join(PENDING_SET_DIR);
    if pending.exists() {
        if !pending.is_dir() || !pending.join(MANIFEST_FILE).is_file() {
            return Err(UpdateError::Stage(format!(
                "pending update is incomplete while a previous set exists: {}",
                pending.display()
            )));
        }
        std::fs::remove_dir_all(previous)?;
    } else {
        std::fs::rename(previous, pending)?;
    }
    Ok(())
}

fn persist_applied_generation(
    root: &Path,
    manifest: &UpdateSetManifest,
) -> Result<(), UpdateError> {
    validate_expected_sha(&manifest.source_server_sha256)?;
    if manifest.source_build_version.is_empty() || manifest.source_build_version.len() > 128 {
        return Err(UpdateError::Stage(
            "staged update has an invalid source build version".into(),
        ));
    }
    let mut server_components = manifest
        .components
        .iter()
        .filter(|component| matches!(component.target, UpdateTarget::CurrentExecutable));
    let target_server_sha256 = server_components
        .next()
        .ok_or_else(|| UpdateError::Stage("staged update has no server component".into()))?
        .sha256
        .clone();
    if server_components.next().is_some() {
        return Err(UpdateError::Stage(
            "staged update has duplicate server components".into(),
        ));
    }
    validate_expected_sha(&target_server_sha256)?;
    require_file_hash(
        &manifest.bound_executable,
        &target_server_sha256,
        "committed server executable",
    )?;
    let generation = AppliedGeneration {
        format_version: 1,
        bound_executable: manifest.bound_executable.clone(),
        source_build_version: manifest.source_build_version.clone(),
        source_server_sha256: manifest.source_server_sha256.clone(),
        target_server_sha256,
    };
    write_json_atomic(&root.join(APPLIED_GENERATION_FILE), &generation)
}

fn applied_generation_requires_reexec(
    root: &Path,
    current_exe: &Path,
    current_build_version: &str,
) -> Result<bool, UpdateError> {
    let path = root.join(APPLIED_GENERATION_FILE);
    if !ensure_reserved_file_path(&path, "applied update generation")? {
        return Ok(false);
    }
    let generation: AppliedGeneration = read_json(&path)?;
    if generation.format_version != 1 || !paths_equal(current_exe, &generation.bound_executable) {
        return Err(UpdateError::Stage(
            "applied update generation does not match this installation".into(),
        ));
    }
    validate_expected_sha(&generation.source_server_sha256)?;
    validate_expected_sha(&generation.target_server_sha256)?;
    if generation
        .source_server_sha256
        .eq_ignore_ascii_case(&generation.target_server_sha256)
        || super::is_newer_version(current_build_version, &generation.source_build_version)
    {
        return Ok(false);
    }
    Ok(sha256_file(current_exe)?.eq_ignore_ascii_case(&generation.target_server_sha256))
}

fn process_installation_locks() -> &'static (Mutex<HashSet<String>>, Condvar) {
    PROCESS_INSTALLATION_LOCKS.get_or_init(|| (Mutex::new(HashSet::new()), Condvar::new()))
}

fn installation_staging_dir(
    binary_name: &str,
    canonical_executable: &Path,
) -> Result<PathBuf, UpdateError> {
    if super::dirs_data_dir().is_none() {
        return Err(UpdateError::Stage(
            "cannot determine the current user's update staging directory".into(),
        ));
    }
    let installation_id = sha256_bytes(path_key(canonical_executable).as_bytes());
    Ok(staging_dir(binary_name)?
        .join("installations")
        .join(installation_id))
}

fn acquire_installation_lock(
    root: &Path,
    canonical_executable: &Path,
    timeout: Duration,
) -> Result<InstallationLock, UpdateError> {
    let started = Instant::now();
    let process =
        acquire_process_installation_lock(path_key(canonical_executable), started, timeout)?;
    std::fs::create_dir_all(root)?;
    let lock_path = root.join(TRANSACTION_LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    loop {
        match FileExt::try_lock(&file) {
            Ok(()) => {
                return Ok(InstallationLock {
                    file,
                    _process: process,
                });
            }
            Err(TryLockError::WouldBlock) => {
                wait_for_installation_lock(started, timeout, "update transaction file lock")?;
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

fn acquire_process_installation_lock(
    key: String,
    started: Instant,
    timeout: Duration,
) -> Result<ProcessInstallationGuard, UpdateError> {
    let (locks, wake) = process_installation_locks();
    let mut held = locks.lock().unwrap_or_else(|error| error.into_inner());
    loop {
        if held.insert(key.clone()) {
            return Ok(ProcessInstallationGuard { key });
        }
        let remaining = remaining_lock_time(started, timeout, "in-process update mutex")?;
        let (next, _) = wake
            .wait_timeout(held, remaining)
            .unwrap_or_else(|error| error.into_inner());
        held = next;
    }
}

fn wait_for_installation_lock(
    started: Instant,
    timeout: Duration,
    target: &str,
) -> Result<(), UpdateError> {
    let remaining = remaining_lock_time(started, timeout, target)?;
    std::thread::sleep(UPDATE_LOCK_BACKOFF.min(remaining));
    Ok(())
}

fn remaining_lock_time(
    started: Instant,
    timeout: Duration,
    target: &str,
) -> Result<Duration, UpdateError> {
    timeout.checked_sub(started.elapsed()).ok_or_else(|| {
        UpdateError::Stage(format!(
            "timed out waiting for {target} after {}ms",
            timeout.as_millis()
        ))
    })
}

fn unique_nonce() -> Result<String, UpdateError> {
    Ok(format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| UpdateError::Stage(error.to_string()))?
            .as_nanos()
    ))
}

fn validate_single_binary_manifest(
    manifest: &UpdateSetManifest,
    current_exe: &Path,
) -> Result<(), UpdateError> {
    if manifest.format_version != 2 {
        return Err(UpdateError::Stage(
            "unsupported staged update-set format".into(),
        ));
    }
    if !paths_equal(current_exe, &manifest.bound_executable) {
        return Err(UpdateError::Stage(format!(
            "staged update belongs to a different executable: {}",
            manifest.bound_executable.display()
        )));
    }
    if manifest.components.len() != 1
        || !matches!(
            manifest.components[0].target,
            UpdateTarget::CurrentExecutable
        )
    {
        return Err(UpdateError::Stage(
            "single binary update contains foreign or sibling components".into(),
        ));
    }
    Ok(())
}

fn validate_manifest_shape(manifest: &UpdateSetManifest) -> Result<(), UpdateError> {
    if manifest.format_version != 2 {
        return Err(UpdateError::Stage(
            "unsupported staged update-set format".into(),
        ));
    }
    validate_expected_sha(&manifest.source_server_sha256)?;
    if manifest.components.is_empty() {
        return Err(UpdateError::Stage(
            "staged update set must contain at least one component".into(),
        ));
    }
    for (index, component) in manifest.components.iter().enumerate() {
        let expected_file = format!("component-{index}.bin");
        if component.staged_file != expected_file {
            return Err(UpdateError::Stage(format!(
                "invalid staged component path: {:?}",
                component.staged_file
            )));
        }
        validate_target(&component.target)?;
        validate_expected_sha(&component.sha256)?;
    }
    Ok(())
}

fn is_rejectable_manifest_read_error(error: &UpdateError) -> bool {
    matches!(error, UpdateError::Json(_))
        || matches!(error, UpdateError::Io(error) if error.kind() == std::io::ErrorKind::NotFound)
}

fn reject_or_return<T>(
    policy: UpdateSetPolicy,
    root: &Path,
    pending: &Path,
    error: UpdateError,
) -> Result<T, UpdateError> {
    if policy == UpdateSetPolicy::CurrentExecutableOnly {
        reject_pending_set(root, pending, error)
    } else {
        Err(error)
    }
}

fn reject_pending_set<T>(
    root: &Path,
    pending: &Path,
    error: UpdateError,
) -> Result<T, UpdateError> {
    let reason = error.to_string();
    let rejected = root.join(format!("{REJECTED_SET_PREFIX}{}", unique_nonce()?));
    std::fs::rename(pending, &rejected).map_err(|quarantine_error| {
        UpdateError::Stage(format!(
            "invalid staged update ({reason}); quarantine failed: {quarantine_error}"
        ))
    })?;
    tracing::warn!(path = %rejected.display(), %reason, "quarantined invalid staged update");
    Err(UpdateError::RejectedStagedUpdate { reason })
}

fn validate_target(target: &UpdateTarget) -> Result<(), UpdateError> {
    if let UpdateTarget::Sibling { file_name } = target {
        validate_sibling_name(file_name)?;
    }
    Ok(())
}

fn validate_sibling_name(file_name: &str) -> Result<(), UpdateError> {
    let has_only_portable_filename_bytes = file_name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if file_name.is_empty()
        || !has_only_portable_filename_bytes
        || file_name.ends_with('.')
        || file_name.contains(['/', '\\'])
        || matches!(file_name, "." | "..")
        || Path::new(file_name).file_name().and_then(|v| v.to_str()) != Some(file_name)
    {
        return Err(UpdateError::Stage(format!(
            "invalid sibling update target: {file_name:?}"
        )));
    }
    Ok(())
}

fn validate_expected_sha(value: &str) -> Result<(), UpdateError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(UpdateError::Stage(
            "update component requires a 64-character SHA-256 digest".into(),
        ));
    }
    Ok(())
}

fn cli_name() -> String {
    format!("meshy-dcc{}", std::env::consts::EXE_SUFFIX)
}

fn server_name() -> String {
    format!("meshy-dcc-server{}", std::env::consts::EXE_SUFFIX)
}

/// A compatibility link shares the CLI's update slot. A standalone server
/// remains independent even when both binaries contain identical bytes.
pub fn is_server_alias(server: &Path) -> bool {
    let cli = server.with_file_name(cli_name());
    paths_equal(server, &server.with_file_name(server_name()))
        && server.is_file()
        && cli.is_file()
        && !cli.is_symlink()
        && same_file::is_same_file(server, cli).unwrap_or(false)
}

/// A linked server in another installation needs its own staged CLI update.
pub fn shares_update_target(left: &Path, right: &Path) -> bool {
    matches!((canonical_existing(left), canonical_existing(right)),
        (Ok(left), Ok(right)) if paths_equal(&left, &right))
}

/// A relative symlink already follows a rename. A hard link (the per-user
/// Windows install) must move to the new file in the same transaction. Put
/// the link before the primary so the primary is still switched last.
fn plan_server_link(
    entries: &mut Vec<JournalEntry>,
    current_exe: &Path,
    retained_paths: &HashSet<String>,
) -> Result<Option<(PathBuf, PathBuf)>, UpdateError> {
    let Some((primary, siblings)) = entries.split_last_mut() else {
        return Ok(None);
    };
    if !paths_equal(&primary.target, current_exe)
        || !paths_equal(current_exe, &current_exe.with_file_name(cli_name()))
    {
        return Ok(None);
    }
    let server = current_exe.with_file_name(server_name());
    if server.is_symlink() || !is_server_alias(&server) {
        return Ok(None);
    }
    if siblings
        .iter()
        .any(|entry| paths_equal(&entry.target, &server))
    {
        return Err(UpdateError::Stage(
            "duplicate target for linked server".into(),
        ));
    }
    let (prepared, backup) = transaction_paths(&server, &server_name(), retained_paths)?;
    if ensure_reserved_file_path(&prepared, "prepared server link")? {
        return Err(UpdateError::Stage(format!(
            "prepared server link already exists: {}",
            prepared.display()
        )));
    }
    primary.restore_by_link = true;
    let link = (primary.prepared.clone(), prepared.clone());
    let alias = JournalEntry {
        target: server,
        prepared,
        backup,
        ..primary.clone()
    };
    entries.insert(entries.len() - 1, alias);
    Ok(Some(link))
}

impl UpdateJournal {
    fn applying_link(&self, cli: &Path) -> Option<(&JournalEntry, &JournalEntry)> {
        let [.., alias, primary] = self.entries.as_slice() else {
            return None;
        };
        (self.state == JournalState::Applying
            && alias.restore_by_link
            && primary.restore_by_link
            && paths_equal(cli, &cli.with_file_name(cli_name()))
            && paths_equal(&primary.target, cli)
            && paths_equal(&alias.target, &cli.with_file_name(server_name()))
            && alias.original_sha256 == primary.original_sha256
            && alias.expected_sha256 == primary.expected_sha256)
            .then_some((alias, primary))
    }
}

// Between the two renames the server already runs the new image, while
// the CLI is still old or only its backup exists. Look up the CLI journal
// without changing it. Apply and clear reread it under the installation lock.
fn recovery_target(binary_name: &str, path: &Path) -> Result<PathBuf, UpdateError> {
    let resolved = canonical_existing(path)?;
    if paths_equal(&resolved, &resolved.with_file_name(server_name())) {
        let cli = resolved.with_file_name(cli_name());
        let pending = installation_staging_dir(binary_name, &cli)?.join(PENDING_SET_DIR);
        if let Ok(journal) = read_json::<UpdateJournal>(&pending.join(JOURNAL_FILE))
            && let Some((alias, primary)) = journal.applying_link(&cli)
            && !cli.is_symlink()
            && same_file::is_same_file(&resolved, &primary.prepared).unwrap_or(false)
            && sha256_file(&resolved)?.eq_ignore_ascii_case(&alias.expected_sha256)
        {
            return Ok(cli);
        }
    }
    Ok(resolved)
}

// Windows cannot unlink a running server image during rollback. When only
// the final CLI rename remains, finish the verified pair in place instead.
fn finish_linked_cli(
    journal: &UpdateJournal,
    manifest: &UpdateSetManifest,
) -> Result<bool, UpdateError> {
    let cli = &manifest.bound_executable;
    let Some((alias, primary)) = journal.applying_link(cli) else {
        return Ok(false);
    };
    if journal.entries.len() != 2
        || validate_single_binary_manifest(manifest, cli).is_err()
        || primary.expected_sha256 != manifest.components[0].sha256
        || primary.original_sha256.as_ref() != Some(&manifest.source_server_sha256)
    {
        return Ok(false);
    }
    // A second interruption can occur after the rename but before commit.
    let installed = !ensure_reserved_file_path(&primary.prepared, "prepared CLI")?;
    let image = if installed { cli } else { &primary.prepared };
    if !same_file::is_same_file(&alias.target, image).unwrap_or(false)
        || (installed && !primary.backup.exists())
        || !ensure_reserved_file_path(&alias.target, "installed server link")?
        || sha256_file(&alias.target)? != primary.expected_sha256
    {
        return Ok(false);
    }
    require_file_hash(image, &primary.expected_sha256, "linked CLI")?;
    require_file_hash(
        &alias.backup,
        &manifest.source_server_sha256,
        "server backup",
    )?;
    if !installed && ensure_reserved_file_path(cli, "CLI target")? {
        require_file_hash(cli, &manifest.source_server_sha256, "CLI target")?;
        if ensure_reserved_file_path(&primary.backup, "CLI backup")?
            || !same_file::is_same_file(&alias.backup, cli)?
        {
            return Ok(false);
        }
        std::fs::rename(cli, &primary.backup)?;
    } else {
        require_file_hash(
            &primary.backup,
            &manifest.source_server_sha256,
            "CLI backup",
        )?;
    }
    if !installed {
        std::fs::rename(&primary.prepared, cli)?;
    }
    Ok(true)
}

fn canonical_existing(path: &Path) -> Result<PathBuf, UpdateError> {
    if !path.is_file() {
        return Err(UpdateError::Stage(format!(
            "bound executable does not exist: {}",
            path.display()
        )));
    }
    let resolved = std::fs::canonicalize(path)?;
    // canonicalize follows symlinks but keeps a hard link's filename.
    if is_server_alias(&resolved) {
        return Ok(resolved.with_file_name(cli_name()));
    }
    Ok(resolved)
}

fn target_key(target: &UpdateTarget) -> String {
    match target {
        UpdateTarget::CurrentExecutable => "current".into(),
        UpdateTarget::Sibling { file_name } => {
            format!("sibling:{}", file_name.to_ascii_lowercase())
        }
    }
}

fn path_key(path: &Path) -> String {
    let value = path.to_string_lossy();
    if cfg!(windows) {
        value.to_ascii_lowercase()
    } else {
        value.into_owned()
    }
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    path_key(left) == path_key(right)
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), UpdateError> {
    use std::io::Write as _;

    let parent = path
        .parent()
        .ok_or_else(|| UpdateError::Stage("update journal has no parent directory".into()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    let bytes = serde_json::to_vec_pretty(value)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .map_err(|error| UpdateError::Io(error.error))?;
    Ok(())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, UpdateError> {
    let bytes = std::fs::read(path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests;
