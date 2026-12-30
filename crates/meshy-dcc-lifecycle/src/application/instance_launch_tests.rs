//! Tests for the project-bound start-instance lifecycle.

use super::*;
use crate::domain::start_instance::{
    LAUNCH_PLAN_DIR_NAME, PLACEHOLDER_DCC_TYPE, PLACEHOLDER_EXECUTABLE, PLACEHOLDER_PROJECT,
    PROJECT_LAUNCH_PLAN_RELATIVE_PATH,
};
use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::DispatchStatus;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

// ── Fixtures ───────────────────────────────────────────────────────────────

#[test]
#[cfg(unix)]
fn host_spawn_rebinds_ui_target_without_losing_launch_context() {
    const FIXTURE: &str = "MESHY_DCC_TEST_HOST_UI_TARGET_FIXTURE";
    use meshy_dcc_gateway_ensure::HOST_UI_TARGET_ENV;
    if let Some(root) = std::env::var_os(FIXTURE) {
        let root = PathBuf::from(root);
        let report = root.join("child-context.txt");
        let mut script = HOST_UI_TARGET_ENV
            .iter()
            .map(|key| format!("test -z \"${{{key}+x}}\" || exit 91\n"))
            .collect::<String>();
        script.push_str(concat!(
            "export MESHY_DCC_UI_CONTROL_PROCESS_ID=$$\n",
            "printf '%s\\n' \"$MESHY_DCC_UI_CONTROL_PROCESS_ID\" ",
            "\"$MESHY_DCC_START_OPERATION_ID\" \"$MESHY_DCC_START_PROJECT\" ",
            "\"$MESHY_DCC_START_DCC_TYPE\" \"$MESHY_DCC_REGISTRY_DIR\" ",
            "\"$MESHY_DCC_DATA_DIR\" \"$MESHY_DCC_CATALOG_PATH\" ",
            "\"$MESHY_DCC_GATEWAY_PORT\" \"$MESHY_DCC_CONTEXT_BUNDLE\" ",
            "\"$MESHY_DCC_PROJECT\" \"$MESHY_DCC_PACKAGE_PROVENANCE\" ",
            "\"$MESHY_DCC_UI_CONTROL_BACKEND\" > \"$1\""
        ));
        let plan = LaunchPlan {
            dcc_type: "custom-host".into(),
            executable: "/bin/sh".into(),
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                script,
                "fixture".into(),
                report.to_str().unwrap().into(),
            ],
            version: None,
            project_markers: vec![],
            cwd: None,
            source: crate::domain::start_instance::LaunchPlanSource::Explicit,
            plan_path: None,
        };
        let mut child = spawn_host(
            &plan,
            "custom-host",
            Some(&root),
            "new-operation",
            Path::new("launch-registry"),
        )
        .unwrap();
        let pid = child.id().to_string();
        assert!(child.wait().unwrap().success());
        let observed = std::fs::read_to_string(report).unwrap();
        assert_eq!(
            observed.lines().collect::<Vec<_>>(),
            [
                pid.as_str(),
                "new-operation",
                root.to_str().unwrap(),
                "custom-host",
                "launch-registry",
                "fixture-data",
                "fixture-catalog",
                "19866",
                "fixture-context",
                "fixture-workspace",
                "fixture-origin",
                "cua"
            ]
        );
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "application::instance_launch::tests::host_spawn_rebinds_ui_target_without_losing_launch_context"])
        .env(FIXTURE, root.path())
        .envs(HOST_UI_TARGET_ENV.iter().map(|key| (*key, "stale-parent-target")))
        .env(OPERATION_ID_ENV, "old-operation")
        .env(PROJECT_ENV, "old-project")
        .env(DCC_TYPE_ENV, "old-host")
        .env("MESHY_DCC_REGISTRY_DIR", "fixture-registry")
        .env("MESHY_DCC_DATA_DIR", "fixture-data")
        .env("MESHY_DCC_CATALOG_PATH", "fixture-catalog")
        .env("MESHY_DCC_GATEWAY_PORT", "19866")
        .env("MESHY_DCC_CONTEXT_BUNDLE", "fixture-context")
        .env("MESHY_DCC_PROJECT", "fixture-workspace")
        .env("MESHY_DCC_PACKAGE_PROVENANCE", "fixture-origin")
        .env("MESHY_DCC_UI_CONTROL_BACKEND", "cua")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    assert!(root.path().join("child-context.txt").is_file());
}

/// launchd ends the process group of a service with it, so an app the gateway
/// starts leads a group of its own, with and without a project.
#[test]
#[cfg(unix)]
fn a_host_and_what_it_starts_get_a_process_group_of_their_own() {
    let root = tempfile::tempdir().unwrap();
    for project in [None, Some(root.path())] {
        let started = root.path().join("started");
        let plan = LaunchPlan {
            dcc_type: "custom-host".into(),
            executable: "/bin/sh".into(),
            argv: [
                "/bin/sh",
                "-c",
                "sleep 60 & echo $! > \"$1.part\" && mv \"$1.part\" \"$1\" && wait",
                "fixture",
                started.to_str().unwrap(),
            ]
            .map(String::from)
            .to_vec(),
            version: None,
            project_markers: vec![],
            cwd: None,
            source: crate::domain::start_instance::LaunchPlanSource::Explicit,
            plan_path: None,
        };
        let mut host = spawn_host(&plan, "custom-host", project, "operation", root.path()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !started.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let child: i32 = std::fs::read_to_string(&started)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let pid = host.id() as i32;
        // SAFETY: getpgid takes any process ID and only reads.
        let groups = unsafe { [libc::getpgid(pid), libc::getpgid(child)] };
        let _ = host.kill();
        let _ = host.wait();
        // SAFETY: the fixture's own child, which the wait above did not end.
        unsafe { libc::kill(child, libc::SIGKILL) };
        assert_eq!(groups, [pid, pid], "project: {project:?}");
        std::fs::remove_file(&started).unwrap();
    }
}

/// A cross-platform executable that exits immediately. Used to prove the launch
/// stage really spawns a process without needing a DCC installed.
fn noop_executable() -> (std::path::PathBuf, &'static str) {
    if cfg!(windows) {
        let comspec = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        (std::path::PathBuf::from(comspec), "/c")
    } else {
        (std::path::PathBuf::from("/bin/sh"), "-c")
    }
}

fn write_project_plan(project: &Path, executable: &Path, argv: &[String]) {
    let plan_dir = project.join(".meshy-dcc");
    std::fs::create_dir_all(&plan_dir).unwrap();
    let document = serde_json::json!({
        "schema_version": 1,
        "dcc_type": "unity",
        "executable": executable.display().to_string(),
        "argv": argv,
        "version": "2022.3.10f1",
        "project_markers": ["ProjectSettings/ProjectVersion.txt"],
    });
    std::fs::write(
        plan_dir.join("launch-plan.json"),
        serde_json::to_string(&document).unwrap(),
    )
    .unwrap();
}

/// A project directory carrying its adapter markers and a validated launch plan.
fn project_with_plan(root: &Path, name: &str, argv: &[String]) -> std::path::PathBuf {
    let project = root.join(name);
    std::fs::create_dir_all(project.join("ProjectSettings")).unwrap();
    std::fs::write(
        project.join("ProjectSettings").join("ProjectVersion.txt"),
        b"m_EditorVersion: 2022.3.10f1",
    )
    .unwrap();
    let (executable, _) = noop_executable();
    write_project_plan(&project, &executable, argv);
    project
}

fn request(project: &Path, registry: &Path, timeout_ms: u64) -> StartInstanceRequest {
    StartInstanceRequest {
        dcc_type: "unity".to_string(),
        project: project.to_path_buf(),
        launch_plan: None,
        version: None,
        wait_ready: false,
        timeout: Duration::from_millis(timeout_ms),
        interval: Duration::from_millis(50),
        required: Vec::new(),
        authorized: true,
        dry_run: false,
        registry_dir: registry.to_path_buf(),
        instance_id: None,
        invocation: Default::default(),
    }
}

/// One shared registry handle per directory.
///
/// `FileRegistry` holds an exclusive lock per registered row; dropping the
/// handle makes the row look dead to the next reader, so a fixture that
/// registers and returns would silently unregister the instance it just
/// created. Tests keep the handle for the lifetime of the process.
fn registry_handle(dir: &Path) -> Arc<FileRegistry> {
    static HANDLES: OnceLock<Mutex<HashMap<std::path::PathBuf, Arc<FileRegistry>>>> =
        OnceLock::new();
    let mut handles = HANDLES.get_or_init(Default::default).lock().unwrap();
    handles
        .entry(dir.to_path_buf())
        .or_insert_with(|| Arc::new(FileRegistry::new(dir.to_path_buf()).unwrap()))
        .clone()
}

fn register(dir: &Path, dcc_type: &str, port: u16, metadata: &[(&str, &str)]) -> ServiceEntry {
    let registry = registry_handle(dir);
    let mut entry = ServiceEntry::new(dcc_type, "127.0.0.1", port);
    entry.metadata.insert(
        "dispatch_status".to_string(),
        DispatchStatus::Ready.to_string(),
    );
    for (key, value) in metadata {
        entry
            .metadata
            .insert((*key).to_string(), (*value).to_string());
    }
    registry.register(entry.clone()).unwrap();
    entry
}

fn register_with_process(
    dir: &Path,
    dcc_type: &str,
    port: u16,
    metadata: &[(&str, &str)],
    pid: Option<u32>,
) -> ServiceEntry {
    let registry = registry_handle(dir);
    let mut entry = ServiceEntry::new(dcc_type, "127.0.0.1", port);
    entry.pid = pid;
    entry.metadata.insert(
        "dispatch_status".to_string(),
        DispatchStatus::Ready.to_string(),
    );
    for (key, value) in metadata {
        entry
            .metadata
            .insert((*key).to_string(), (*value).to_string());
    }
    registry.register(entry.clone()).unwrap();
    entry
}

/// An owned launch whose host (this test process) is running but has not
/// registered: the state a timed-out `start-instance` leaves behind.
fn pending_launch(store: &LifecycleStore, project: &Path, executable: &Path) -> LifecycleOperation {
    let mut pending = LifecycleOperation::new("pending-op", "unity", project, executable, None);
    pending.launched = true;
    pending.owned = true;
    pending.pid = Some(std::process::id());
    pending.blocking_state = Some(BlockingState::Timeout.as_str().to_string());
    store.save(&pending).unwrap();
    pending
}

fn managed(owner: &str) -> crate::domain::start_instance::ManagedOperation {
    crate::domain::start_instance::ManagedOperation {
        request_id: format!("request-{owner}"),
        action: "start".into(),
        owner: owner.into(),
        payload_digest: "fixture".into(),
        state: "running".into(),
        controller_pid: std::process::id(),
        agent_context: Value::Null,
        result: None,
        error: None,
    }
}

fn argv_for(executable: &Path, flag: &str) -> Vec<String> {
    vec![
        PLACEHOLDER_EXECUTABLE.to_string(),
        flag.to_string(),
        "exit 0".to_string(),
        PLACEHOLDER_PROJECT.to_string(),
    ]
    .into_iter()
    .map(|token| token.replace(PLACEHOLDER_EXECUTABLE, &executable.display().to_string()))
    .collect()
}

// ── Stage: resolve plan ────────────────────────────────────────────────────

#[test]
fn prior_owned_pid_and_operation_cannot_reuse_a_host_observed_in_another_project() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("project-a");
    let b = temp.path().join("project-b");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let registry = temp.path().join("registry");
    let id = uuid::Uuid::new_v4().to_string();
    let mut entry = ServiceEntry::new("unity", "127.0.0.1", 9);
    entry.pid = Some(std::process::id());
    entry
        .metadata
        .insert("meshy_dcc_operation_id".into(), id.clone());
    entry
        .metadata
        .insert("meshy_dcc_project".into(), a.display().to_string());
    entry
        .metadata
        .insert("project".into(), b.display().to_string());
    registry_handle(&registry).register(entry.clone()).unwrap();
    let mut original = LifecycleOperation::new(&id, "unity", &a, Path::new("fixture"), None);
    original.pid = entry.pid;
    original.launched = true;
    original.owned = true;
    original.instance_id = Some(entry.instance_id.to_string());
    let store = LifecycleStore::new(&registry);
    store.save(&original).unwrap();
    assert!(matches!(
        find_reusable(&registry, "unity", &a, &store, None).unwrap(),
        Reuse::None
    ));
    assert!(
        entry_project(&entry).is_none(),
        "conflicting project aliases are not ownership evidence"
    );
}

#[test]
fn registration_rejects_contradictory_project_before_operation_or_pid_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let other = temp.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let mut stale = ServiceEntry::new("unity", "127.0.0.1", 9);
    stale.pid = Some(1234);
    stale
        .metadata
        .insert("meshy_dcc_operation_id".into(), "original".into());
    stale
        .metadata
        .insert("project".into(), other.display().to_string());
    assert!(select_registration(&[stale.clone()], temp.path(), "original", Some(1234)).is_none());
    let mut matching = ServiceEntry::new("unity", "127.0.0.1", 10);
    matching
        .metadata
        .insert("project".into(), temp.path().display().to_string());
    assert_eq!(
        select_registration(
            &[stale.clone(), matching.clone()],
            temp.path(),
            "original",
            Some(1234)
        )
        .unwrap()
        .instance_id,
        matching.instance_id
    );
    stale.metadata.remove("project");
    assert_eq!(
        select_registration(&[stale.clone()], temp.path(), "original", Some(1234))
            .unwrap()
            .instance_id,
        stale.instance_id,
        "unbound legacy rows retain their explicit operation/PID fallback"
    );
}

#[tokio::test]
async fn no_published_plan_fails_closed_with_launch_plan_missing() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("MyProject");
    std::fs::create_dir_all(&project).unwrap();
    let registry = dir.path().join("registry");

    let value = start_instance(request(&project, &registry, 200))
        .await
        .unwrap();

    assert_eq!(value["ok"], false);
    assert_eq!(value["blocking_state"], "launch_plan_missing");
    assert_eq!(value["stage"], "resolve_plan");
    assert_eq!(value["next_action"]["id"], "install_adapter");
    assert!(
        value["diagnostics"]["searched"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| {
                path.as_str()
                    .unwrap()
                    .replace('\\', "/")
                    .contains(PROJECT_LAUNCH_PLAN_RELATIVE_PATH)
            })
    );
}

#[cfg(unix)]
#[test]
fn a_project_must_be_searchable_but_need_not_be_listable() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("private");
    std::fs::create_dir(&project).unwrap();
    let set_mode = |mode| {
        std::fs::set_permissions(&project, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o111);
    assert!(check_project_dir(&project).is_ok());
    set_mode(0);
    // Root can still enter this directory.
    let denied = project.join("child").metadata().unwrap_err().kind()
        == std::io::ErrorKind::PermissionDenied;
    let result = check_project_dir(&project);
    set_mode(0o700);
    if denied {
        assert_eq!(result, Err(ProjectPathError::Inaccessible));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_project_symlink_loop_is_inaccessible_not_missing() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("loop");
    std::os::unix::fs::symlink(&project, &project).unwrap();
    let registry = dir.path().join("registry");
    let result = start_instance(request(&project, &registry, 200))
        .await
        .unwrap();
    assert_eq!(result["reason"], "project_inaccessible");
    assert!(!registry.exists());
}

#[tokio::test]
async fn a_project_removed_while_queued_is_refused_before_plan_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let project = dir.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let lock = project_lock(&registry, "unity", &project).await.unwrap();
    let mut start = Box::pin(start_instance(request(&project, &registry, 3_000)));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut start)
            .await
            .is_err()
    );
    std::fs::remove_dir(&project).unwrap();
    drop(lock);
    let result = start.await.unwrap();
    assert_eq!(result["reason"], "project_not_found");
    assert_eq!(result["launched"], false);
}

#[tokio::test]
async fn a_refused_project_path_names_its_cause_and_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("scene.blend");
    std::fs::write(&file, b"scene").unwrap();
    let registry = dir.path().join("registry");

    for (project, reason) in [
        (dir.path().join("Missing"), "project_not_found"),
        (file.clone(), "project_not_directory"),
        #[cfg(unix)]
        (file.join("inside"), "project_not_directory"),
    ] {
        for dry_run in [false, true] {
            let mut request = request(&project, &registry, 200);
            request.dry_run = dry_run;
            let value = start_instance(request).await.unwrap();

            assert_eq!(value["ok"], false);
            assert_eq!(value["launched"], false);
            assert_eq!(value["blocking_state"], "project_not_found");
            assert_eq!(value["stage"], "project_binding");
            assert_eq!(value["category"], "invalid_input");
            assert_eq!(value["reason"], reason, "{value}");
            assert_eq!(value["input"]["field"], "project");
            assert_eq!(value["retryable"], false);
            assert_eq!(value["next_action"]["id"], "fix_project_path");
        }
    }
    assert!(
        !registry.exists(),
        "a refused path must record no operation"
    );
}

#[tokio::test]
async fn missing_project_marker_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("WrongProject");
    std::fs::create_dir_all(&project).unwrap();
    let (executable, flag) = noop_executable();
    write_project_plan(&project, &executable, &argv_for(&executable, flag));
    let registry = dir.path().join("registry");

    let value = start_instance(request(&project, &registry, 200))
        .await
        .unwrap();

    assert_eq!(value["ok"], false);
    assert_eq!(value["blocking_state"], "project_marker_missing");
    assert_eq!(
        value["diagnostics"]["missing_marker"],
        "ProjectSettings/ProjectVersion.txt"
    );
}

#[tokio::test]
async fn dry_run_reports_the_resolved_plan_without_launching() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");

    let mut request = request(&project, &registry, 200);
    request.dry_run = true;
    request.authorized = false;
    let value = start_instance(request).await.unwrap();

    assert_eq!(value["ok"], true);
    assert_eq!(value["dry_run"], true);
    assert_eq!(value["would_launch"], true);
    assert_eq!(value["launch_plan"]["source"], "project_receipt");
    assert_eq!(
        value["launch_plan"]["executable"],
        executable.display().to_string()
    );
    assert_eq!(value["next_action"]["id"], "authorize_launch");
    // Nothing may be launched on a dry run, so no operation is recorded.
    assert!(
        LifecycleStore::new(&registry)
            .find_owned("unity", &project)
            .unwrap()
            .is_none()
    );
}

// ── Stage: authorization ───────────────────────────────────────────────────

#[tokio::test]
async fn launching_a_gui_host_requires_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");

    let mut request = request(&project, &registry, 200);
    request.authorized = false;
    let value = start_instance(request).await.unwrap();

    assert_eq!(value["ok"], false);
    assert_eq!(value["blocking_state"], "authorization_required");
    assert_eq!(value["stage"], "authorization");
    assert_eq!(value["next_action"]["id"], "authorize_launch");
    // The prompt names the exact host and version the operator is authorizing.
    let message = value["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&executable.display().to_string()),
        "{message}"
    );
    assert!(message.contains("2022.3.10f1"), "{message}");
    assert!(
        LifecycleStore::new(&registry)
            .find_owned("unity", &project)
            .unwrap()
            .is_none()
    );
}

// ── Stage: launch + registration ───────────────────────────────────────────

#[tokio::test]
async fn launch_is_reported_and_registration_timeout_is_structured() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["ok"], false);
    assert_eq!(value["blocking_state"], "timeout");
    assert_eq!(value["timeout_stage"], "registration");
    assert_eq!(value["category"], "outcome_unknown");
    assert_eq!(value["reason"], "outcome_unknown");
    assert_eq!(value["retryable"], false);
    assert_eq!(value["next_action"]["id"], "check_running_host");
    assert!(value["pid"].as_u64().is_some(), "a pid must be reported");

    let store = LifecycleStore::new(&registry);
    let operation = store
        .find_owned("unity", &project)
        .unwrap()
        .expect("the launch must be recorded as an owned operation");
    assert!(operation.launched);
    assert!(operation.owned);
    assert_eq!(operation.instance_id, None);
}

#[tokio::test]
async fn launched_host_registers_and_is_selected_by_its_project_binding() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");

    // Simulate the launched host registering shortly after spawn, the way an
    // adapter stamps its project binding into the FileRegistry row.
    let spawn_registry = registry.clone();
    let spawn_project = project.display().to_string();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        register(
            &spawn_registry,
            "unity",
            18080,
            &[
                ("meshy_dcc_project", &spawn_project),
                ("window_handle", "0x0012ab"),
                ("compiling", "false"),
            ],
        );
    });

    let value = start_instance(request(&project, &registry, 3_000))
        .await
        .unwrap();

    assert_eq!(value["ok"], true);
    assert_eq!(value["launched"], true);
    assert_eq!(value["reused"], false);
    assert!(value["instance_id"].as_str().is_some());
    assert_eq!(value["window_handle"], "0x0012ab");
    assert_eq!(value["host_progress"]["compiling"], "false");
    assert_eq!(value["dispatch_state"], "ready");
    assert_eq!(value["stage"], "terminal");
    assert_eq!(value["blocking_state"], "none");
}

// ── Stage: reuse / convergence ─────────────────────────────────────────────

#[tokio::test]
async fn existing_project_bound_instance_is_reused_without_launching() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    register(
        &registry,
        "unity",
        18080,
        &[("meshy_dcc_project", &project.display().to_string())],
    );

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["ok"], true);
    assert_eq!(value["ready"], true);
    assert_eq!(value["reused"], true);
    assert_eq!(value["launched"], false);
    assert_eq!(value["owned"], false);
    assert_eq!(value["stage"], "terminal");
    assert_eq!(value["converged_on_operation_id"], serde_json::Value::Null);
}

#[tokio::test]
async fn second_identical_request_converges_on_the_same_instance() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    register(
        &registry,
        "unity",
        18080,
        &[("meshy_dcc_project", &project.display().to_string())],
    );

    let first = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();
    let second = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(first["instance_id"], second["instance_id"]);
    assert!(first["operation_id"] != second["operation_id"]);
    assert_eq!(second["reused"], true);
    assert_eq!(second["launched"], false);
    assert_eq!(second["converged_on_operation_id"], first["operation_id"]);
    assert_eq!(second["owned"], false);
}

#[tokio::test]
async fn retry_while_owned_launch_is_pending_does_not_spawn_a_second_host() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "ProjectA", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    let mut pending = pending_launch(&store, &project, &executable);

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["launched"], false);
    assert_eq!(value["blocking_state"], "adapter_bootstrap");
    assert_eq!(value["category"], "outcome_unknown");
    assert_eq!(value["retryable"], false);
    assert_eq!(value["next_action"]["id"], "check_running_host");
    assert_eq!(value["converged_on_operation_id"], "pending-op");
    assert_eq!(
        store
            .find_owned("unity", &project)
            .unwrap()
            .unwrap()
            .operation_id,
        "pending-op"
    );

    // A host that registered under another project is no longer starting.
    let elsewhere = dir.path().join("ProjectB");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let moved = register(
        &registry,
        "unity",
        18081,
        &[
            ("meshy_dcc_operation_id", "pending-op"),
            ("meshy_dcc_project", &elsewhere.display().to_string()),
        ],
    );
    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();
    assert_eq!(value["launched"], true, "{value}");
    registry_handle(&registry).deregister(&moved.key()).unwrap();

    // The same pid now names a process that started after the record was
    // written: the recorded host is gone and its id was reused, so the retry
    // launches instead of waiting on an unrelated process forever.
    pending.created_at_unix = 1;
    pending.updated_at_unix = 1;
    store.save(&pending).unwrap();
    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();
    assert_eq!(value["launched"], true, "{value}");
    assert_eq!(value["converged_on_operation_id"], serde_json::Value::Null);
}

#[tokio::test]
async fn retry_waits_for_a_pending_launch_to_register_and_reuses_it() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "ProjectA", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    pending_launch(&store, &project, &executable);

    let late_registry = registry.clone();
    let late_project = project.display().to_string();
    let late = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        register(
            &late_registry,
            "unity",
            18080,
            &[
                ("meshy_dcc_operation_id", "pending-op"),
                ("meshy_dcc_project", &late_project),
            ],
        )
    });

    let value = start_instance(request(&project, &registry, 3_000))
        .await
        .unwrap();
    let entry = late.await.unwrap();

    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["launched"], false);
    assert_eq!(value["reused"], true);
    assert_eq!(value["instance_id"], entry.instance_id.to_string());
    assert_eq!(value["owned"], false);
    assert!(value["converged_on_operation_id"].is_null());
}

#[tokio::test]
async fn a_launch_marker_without_process_evidence_cannot_authorize_stop() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "ProjectA", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    pending_launch(&store, &project, &executable);

    let entry = register(
        &registry,
        "unity",
        18080,
        &[
            ("meshy_dcc_operation_id", "pending-op"),
            ("meshy_dcc_project", &project.display().to_string()),
        ],
    );

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();
    let entry_id = entry.instance_id.to_string();

    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["reused"], true);
    assert_eq!(value["launched"], false);
    assert_eq!(value["instance_id"], entry_id);
    assert_eq!(value["owned"], false);
    assert!(value["converged_on_operation_id"].is_null());
    assert!(
        store
            .load("pending-op")
            .unwrap()
            .unwrap()
            .instance_id
            .is_none()
    );
    assert!(resolve_owned_operation(&registry, None, None, Some("pending-op")).is_err());
}

#[tokio::test]
async fn unrelated_project_binding_does_not_claim_pending_owner() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "ProjectA", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    pending_launch(&store, &project, &executable);

    let entry = register_with_process(
        &registry,
        "unity",
        18080,
        &[("meshy_dcc_project", &project.display().to_string())],
        Some(std::process::id().saturating_add(1)),
    );
    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["reused"], true);
    assert_eq!(value["instance_id"], entry.instance_id.to_string());
    assert_eq!(
        value["owned"], false,
        "a row the pending launch did not start must not lend its ownership"
    );
    assert_eq!(
        value["converged_on_operation_id"],
        serde_json::Value::Null,
        "an unrelated project-bound row must not report an owner it does not belong to"
    );
    assert_eq!(
        store.load("pending-op").unwrap().unwrap().instance_id,
        None,
        "an unrelated project-bound row must not become stop-owned"
    );
    assert!(resolve_owned_operation(&registry, Some("unity"), None, Some("pending-op")).is_err());
    let reuse = value["operation_id"].as_str().unwrap();
    assert!(resolve_owned_operation(&registry, Some("unity"), None, Some(reuse)).is_err());
}

#[tokio::test]
async fn project_and_pid_without_a_launch_marker_do_not_grant_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "ProjectA", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    pending_launch(&store, &project, &executable);

    // Reuse is possible by project, but a reused PID must never authorize stop.
    let entry = register_with_process(
        &registry,
        "unity",
        18080,
        &[("meshy_dcc_project", &project.display().to_string())],
        Some(std::process::id()),
    );
    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();
    let entry_id = entry.instance_id.to_string();

    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["reused"], true);
    assert_eq!(value["instance_id"], entry_id);
    assert_eq!(value["owned"], false);
    assert!(value["converged_on_operation_id"].is_null());
    assert!(
        store
            .load("pending-op")
            .unwrap()
            .unwrap()
            .instance_id
            .is_none()
    );
}

#[tokio::test]
async fn unbound_reuse_preserves_pending_owner_after_registry_row_disappears() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "ProjectA", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    pending_launch(&store, &project, &executable);

    let entry = register_with_process(
        &registry,
        "unity",
        18080,
        &[("meshy_dcc_project", &project.display().to_string())],
        Some(std::process::id().saturating_add(1)),
    );
    let first = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();
    assert_eq!(first["reused"], true, "{first}");
    registry_handle(&registry).deregister(&entry.key()).unwrap();

    let second = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();
    assert_eq!(second["ok"], false, "{second}");
    assert_eq!(second["launched"], false);
    assert_eq!(second["blocking_state"], "adapter_bootstrap");
    assert_eq!(second["converged_on_operation_id"], "pending-op");
    assert_eq!(
        store
            .find_owned("unity", &project)
            .unwrap()
            .unwrap()
            .operation_id,
        "pending-op",
        "an unowned reuse record must not replace the owner index"
    );
}

#[tokio::test]
async fn a_reused_pid_does_not_tie_an_unrelated_instance_to_a_stale_launch() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "ProjectA", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    // The launch was recorded long before the process now holding its pid
    // started: that process is not the host the launch spawned.
    let mut stale = pending_launch(&store, &project, &executable);
    stale.created_at_unix = 1;
    stale.updated_at_unix = 1;
    store.save(&stale).unwrap();
    // A host the user opened, with no project binding, behind the same pid.
    let unrelated = register_with_process(&registry, "unity", 18080, &[], Some(std::process::id()));

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["launched"], true, "{value}");
    assert_ne!(value["instance_id"], unrelated.instance_id.to_string());
    assert_eq!(
        store.load("pending-op").unwrap().unwrap().instance_id,
        None,
        "an unrelated instance must not become stop-owned by a stale launch"
    );
}

/// macOS reports no start time for a process another user owns, such as
/// launchd (pid 1). A launch whose pid now names such a process cannot be told
/// apart from a reused pid, so it must not block new launches.
#[tokio::test]
#[cfg(target_os = "macos")]
async fn a_launch_pid_now_held_by_another_users_process_does_not_block() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "ProjectA", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    let mut pending = pending_launch(&store, &project, &executable);
    pending.pid = Some(1);
    store.save(&pending).unwrap();

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["launched"], true, "{value}");
    assert_eq!(value["converged_on_operation_id"], serde_json::Value::Null);
}

/// The pid comparison uses the time the pid was recorded. Later writes to
/// the record (a registration timeout, an agent recording the outcome) do not
/// move it, so a process that took the pid in between is not the host.
#[tokio::test]
async fn a_pid_reused_before_the_last_record_write_does_not_block() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "ProjectA", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    let mut pending = pending_launch(&store, &project, &executable);
    // Recorded before this test process (now holding the pid) started, and
    // written again just now.
    pending.pid_recorded_at_unix = Some(1);
    pending.touch();
    store.save(&pending).unwrap();

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["launched"], true, "{value}");
    assert_eq!(value["converged_on_operation_id"], serde_json::Value::Null);
}

#[tokio::test]
async fn an_unreadable_owner_record_does_not_block_a_launch_when_nothing_runs() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "ProjectA", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    pending_launch(&store, &project, &executable);
    std::fs::write(store.dir().join("pending-op.json"), b"{ not json").unwrap();

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["launched"], true, "{value}");
}

#[test]
fn a_process_counts_as_recorded_only_if_it_started_by_the_record() {
    let recorded = 1_712_345_600;
    assert!(started_by_record(recorded - 600, recorded));
    assert!(started_by_record(recorded, recorded));
    // Clock rounding between the process table and the record.
    assert!(started_by_record(
        recorded + PID_RECORD_SLACK_SECS,
        recorded
    ));
    // Any later start is a different process reusing the pid.
    assert!(!started_by_record(recorded + 3, recorded));
    assert!(!started_by_record(recorded + 600, recorded));
    assert_eq!(PID_RECORD_SLACK_SECS, 2);
}

#[test]
fn a_late_registration_is_claimed_only_by_an_owned_unregistered_launch() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    let project = dir.path().join("ProjectA");
    let entry = ServiceEntry::new("unity", "127.0.0.1", 18080);
    let record = |id: &str, owned: bool, instance: Option<&str>| {
        let mut operation =
            LifecycleOperation::new(id, "unity", &project, Path::new("/bin/sh"), None);
        operation.launched = owned;
        operation.owned = owned;
        operation.pid = entry.pid;
        operation.instance_id = instance.map(str::to_string);
        store.save_unbound(&operation).unwrap();
    };
    record("owned-op", true, None);
    record("observer-op", false, None);
    record("registered-op", true, Some("earlier-instance"));
    let mut unpidded =
        LifecycleOperation::new("unpidded-op", "unity", &project, Path::new("/bin/sh"), None);
    unpidded.launched = true;
    unpidded.owned = true;
    store.save_unbound(&unpidded).unwrap();

    for id in ["owned-op", "observer-op", "registered-op"] {
        claim_late_registration(&store, id, &entry).unwrap();
    }
    claim_late_registration(&store, "missing-op", &entry).unwrap();
    // A sidecar row: the ownership checks compare the host's pid.
    let mut sidecar = ServiceEntry::new("unity", "127.0.0.1", 18081);
    sidecar.host_pid = Some(4242);
    claim_late_registration(&store, "unpidded-op", &sidecar).unwrap();
    let claimed = store.load("unpidded-op").unwrap().unwrap();
    assert_eq!(claimed.pid, Some(4242));
    assert!(claimed.pid_recorded_at_unix.is_some());

    let instance = |id: &str| store.load(id).unwrap().unwrap().instance_id;
    assert_eq!(instance("owned-op"), Some(entry.instance_id.to_string()));
    assert_eq!(
        instance("observer-op"),
        None,
        "a launch that does not own its process is never claimed"
    );
    assert_eq!(
        instance("registered-op").as_deref(),
        Some("earlier-instance")
    );
    assert!(store.load("missing-op").unwrap().is_none());
}

#[tokio::test]
async fn project_lock_is_shared_by_every_spelling_of_a_dcc_type() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let project = dir.path().join("ProjectA");
    std::fs::create_dir_all(&project).unwrap();

    let held = project_lock(&registry, "unity", &project).await.unwrap();
    for spelling in ["Unity", " UNITY "] {
        assert!(
            tokio::time::timeout(
                Duration::from_millis(200),
                project_lock(&registry, spelling, &project)
            )
            .await
            .is_err(),
            "'{spelling}' must wait for the lock 'unity' holds"
        );
    }
    drop(held);
    tokio::time::timeout(
        Duration::from_secs(5),
        project_lock(&registry, "Unity", &project),
    )
    .await
    .expect("the lock is free again")
    .unwrap();
}

#[tokio::test]
async fn reuse_keeps_the_launch_owner_and_caller_scoped_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "ProjectA", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    let entry = register(
        &registry,
        "unity",
        18080,
        &[
            ("meshy_dcc_operation_id", "launch-op"),
            ("meshy_dcc_project", &project.display().to_string()),
        ],
    );
    let mut launch = LifecycleOperation::new("launch-op", "unity", &project, &executable, None);
    launch.launched = true;
    launch.owned = true;
    launch.pid = entry.pid;
    launch.instance_id = Some(entry.instance_id.to_string());
    launch.management = Some(managed("agent-a"));
    store.save(&launch).unwrap();
    let owner = || store.find_owned("unity", &project).unwrap().unwrap();

    // A CLI caller converges on the launch it reuses, without becoming the
    // owner every later request converges on.
    let cli = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();
    assert_eq!(cli["reused"], true, "{cli}");
    assert_eq!(cli["converged_on_operation_id"], "launch-op");
    assert_eq!(owner().operation_id, "launch-op");

    // A different agent may reuse the instance but never gains ownership;
    // the agent that launched it keeps ownership across its own reuse.
    for (agent, owned) in [("agent-b", false), ("agent-a", true)] {
        let id = uuid::Uuid::new_v4().to_string();
        let mut operation = LifecycleOperation::new(&id, "unity", &project, Path::new(""), None);
        operation.management = Some(managed(agent));
        store.save(&operation).unwrap();
        let value = start_instance_with_id(request(&project, &registry, 300), id)
            .await
            .unwrap();
        assert_eq!(value["reused"], true, "{value}");
        assert_eq!(value["owned"], owned, "{agent}: {value}");
        assert_eq!(value["converged_on_operation_id"], "launch-op");
        assert_eq!(owner().operation_id, "launch-op");
    }
}

#[tokio::test]
async fn ambiguous_project_binding_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let binding = project.display().to_string();
    register(
        &registry,
        "unity",
        18080,
        &[("meshy_dcc_project", &binding)],
    );
    register(
        &registry,
        "unity",
        18081,
        &[("meshy_dcc_project", &binding)],
    );

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["ok"], false);
    assert_eq!(value["blocking_state"], "ambiguous_reuse");
    assert_eq!(value["reason"], "ambiguous_instance");
    assert_eq!(value["stage"], "reuse");
    assert_eq!(value["next_action"]["id"], "select_exact_instance");
    assert_eq!(
        value["diagnostics"]["candidates"].as_array().unwrap().len(),
        2
    );
}

/// `--instance-id` is advertised as the way out of an ambiguous project
/// binding, so convergence must actually honour it rather than ignore it.
#[tokio::test]
async fn instance_id_disambiguates_an_ambiguous_project_binding() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let binding = project.display().to_string();
    let first = register(
        &registry,
        "unity",
        18080,
        &[("meshy_dcc_project", &binding)],
    );
    let _second = register(
        &registry,
        "unity",
        18081,
        &[("meshy_dcc_project", &binding)],
    );

    let mut request = request(&project, &registry, 300);
    request.instance_id = Some(first.instance_id.to_string());
    let value = start_instance(request).await.unwrap();

    assert_eq!(value["ok"], true);
    assert_eq!(value["reused"], true);
    assert_eq!(value["instance_id"], first.instance_id.to_string());
}

#[tokio::test]
async fn instance_bound_to_another_project_is_never_reused() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let other = dir.path().join("OtherProject");
    std::fs::create_dir_all(&other).unwrap();
    let registry = dir.path().join("registry");
    register(
        &registry,
        "unity",
        18080,
        &[("meshy_dcc_project", &other.display().to_string())],
    );

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["reused"], false);
    let neighbours = value["diagnostics"]["other_project_instances"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(neighbours.len(), 1);
    assert_eq!(neighbours[0]["project"], other.display().to_string());
    // A new host is launched rather than adopting the other project's Editor.
    let operation = LifecycleStore::new(&registry)
        .find_owned("unity", &project)
        .unwrap()
        .unwrap();
    assert!(operation.launched);
}

// ── Stop, then start again ─────────────────────────────────────────────────

/// A host that accepts every safe-stop and reports itself ready. Returns the
/// port it listens on.
async fn spawn_host_fixture() -> u16 {
    use axum::Json;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    let app = axum::Router::new()
        .route(
            "/safe-stop",
            post(|| async { (StatusCode::ACCEPTED, Json(json!({"stopping": true}))) }),
        )
        .route(
            "/v1/readyz",
            get(|| async {
                Json(json!({"ready": true, "readiness": {
                    "process": true, "dcc": true, "skill_catalog": true, "dispatcher": true,
                }}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

/// `meshy-dcc stop-instance` as the CLI runs it on this computer.
async fn stop(registry: &Path, entry: &ServiceEntry) -> Value {
    use crate::domain::rest::StopInstanceRequest;
    local_control::stop_instance_with_tracking(
        registry.to_path_buf(),
        StopInstanceRequest {
            dcc_type: entry.dcc_type.clone(),
            instance_id: entry.instance_id.to_string(),
            expected_owner: None,
            expected_session: None,
            operation_id: None,
            discard_unsaved: false,
        },
    )
    .await
    .unwrap()
}

/// A host keeps its live row for a while after accepting a stop (it saves and
/// quits). Godot 10-18: a start right then reused that row and said ready,
/// and the next call found no instance.
#[tokio::test]
async fn start_after_an_accepted_stop_launches_a_fresh_host_once_the_old_one_exits() {
    let port = spawn_host_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let binding = project.display().to_string();
    let safe_stop = format!("http://127.0.0.1:{port}/safe-stop");
    let old = register(
        &registry,
        "unity",
        port,
        &[
            ("meshy_dcc_project", &binding),
            ("safe_stop_url", &safe_stop),
        ],
    );

    assert_eq!(stop(&registry, &old).await["stopping"], true);

    // The old host exits shortly after; the new one registers once launched.
    let host_registry = registry.clone();
    let host_project = project.clone();
    let old_key = old.key();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        registry_handle(&host_registry)
            .deregister(&old_key)
            .unwrap();
        let store = LifecycleStore::new(&host_registry);
        while !store
            .find_owned("unity", &host_project)
            .unwrap()
            .is_some_and(|operation| operation.launched)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        register(
            &host_registry,
            "unity",
            port,
            &[("meshy_dcc_project", &host_project.display().to_string())],
        );
    });

    let mut request = request(&project, &registry, 5_000);
    request.wait_ready = true;
    let value = start_instance(request).await.unwrap();

    assert_eq!(value["reused"], false, "{value}");
    assert_eq!(value["launched"], true);
    assert_ne!(value["instance_id"], old.instance_id.to_string());
    assert_eq!(value["ready"], true);
}

#[tokio::test]
async fn a_stopping_instance_that_never_exits_is_reported_not_reused() {
    let port = spawn_host_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    let safe_stop = format!("http://127.0.0.1:{port}/safe-stop");
    let old = register(
        &registry,
        "unity",
        port,
        &[
            ("meshy_dcc_project", &project.display().to_string()),
            ("safe_stop_url", &safe_stop),
        ],
    );
    stop(&registry, &old).await;

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["ready"], false);
    assert_eq!(value["stage"], "reuse");
    assert_eq!(value["blocking_state"], "timeout");
    assert_eq!(value["retryable"], false);
    assert_eq!(value["next_action"]["id"], "check_running_host");
    assert!(value.get("category").is_none());
    assert_eq!(
        value["diagnostics"]["stopping"][0],
        format!("unity:{}", local_instance::instance_short(&old))
    );
    // Nothing was launched next to the host that is still closing.
    assert!(
        LifecycleStore::new(&registry)
            .find_owned("unity", &project)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn reuse_with_wait_ready_probes_the_instance_before_claiming_ready() {
    // A port nothing listens on: the row looks dispatch-ready, the host is not.
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    register(
        &registry,
        "unity",
        closed,
        &[("meshy_dcc_project", &project.display().to_string())],
    );

    let mut closed_request = request(&project, &registry, 1_000);
    closed_request.wait_ready = true;
    closed_request.required = vec!["dispatcher".into()];
    let value = start_instance(closed_request).await.unwrap();

    assert_eq!(value["reused"], true);
    assert_eq!(value["ready"], false, "{value}");
    assert_eq!(value["stage"], "readiness");
    let message = value["message"].as_str().unwrap();
    assert!(message.contains("was not ready"), "{message}");
    // The instance is known, so waiting for it is the way on, not a new start.
    assert_eq!(value["category"], "outcome_unknown");
    assert_eq!(value["retryable"], false);
    assert_eq!(value["next_action"]["id"], "wait_for_instance");
    assert_eq!(
        value["next_action"]["command"],
        json!([
            "meshy-dcc",
            "--non-interactive",
            "--output",
            "json",
            "--gateway",
            "local",
            "--no-auto-gateway",
            "--require-gateway=false",
            "--transport",
            "auto",
            "wait-ready",
            "--dcc-type",
            "unity",
            "--instance-id",
            value["instance_id"],
            "--require",
            "dispatcher",
            "--timeout-secs",
            "300"
        ])
    );

    // And a host that answers readyz is reported ready, with its readiness.
    let port = spawn_host_fixture().await;
    let other = project_with_plan(dir.path(), "Other", &argv_for(&executable, flag));
    register(
        &registry,
        "unity",
        port,
        &[("meshy_dcc_project", &other.display().to_string())],
    );
    let mut ready_request = request(&other, &registry, 3_000);
    ready_request.wait_ready = true;
    let value = start_instance(ready_request).await.unwrap();

    assert_eq!(value["reused"], true);
    assert_eq!(value["ready"], true, "{value}");
    assert_eq!(value["readiness"]["dispatcher"], true);
}

// ── Blocking-state classification ──────────────────────────────────────────

#[tokio::test]
async fn restart_required_has_the_same_reason_as_an_import() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    register(
        &registry,
        "unity",
        18080,
        &[
            ("meshy_dcc_project", &project.display().to_string()),
            ("restart_required", "true"),
        ],
    );
    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();
    assert_eq!(value["blocking_state"], "restart_required");
    assert_eq!(value["reason"], "host_restart_required");
    assert_eq!(value["owned"], false);
    assert!(
        !value["next_action"]["command"]
            .to_string()
            .contains("stop-instance")
    );
    assert_eq!(value["retryable"], false);
}

#[tokio::test]
async fn advertised_blocking_state_drives_the_next_action() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");
    register(
        &registry,
        "unity",
        18080,
        &[
            ("meshy_dcc_project", &project.display().to_string()),
            ("license_state", "expired"),
        ],
    );

    let value = start_instance(request(&project, &registry, 300))
        .await
        .unwrap();

    assert_eq!(value["reused"], true);
    assert_eq!(value["ok"], false);
    assert_eq!(value["blocking_state"], "license");
    assert_eq!(value["next_action"]["id"], "resolve_license");
    assert_eq!(value["retryable"], false);
    assert!(value.get("category").is_none(), "the cause is known");
    // The blocking state belongs to the persisted record too, not only to the
    // returned report; a later `stop-instance` reads it from disk.
    let persisted = LifecycleStore::new(&registry)
        .find_owned("unity", &project)
        .unwrap()
        .unwrap();
    assert_eq!(persisted.blocking_state.as_deref(), Some("license"));
}

#[test]
fn registration_prefers_operation_id_over_pid() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let by_operation = register(
        &registry,
        "unity",
        18080,
        &[("meshy_dcc_operation_id", "op-1")],
    );
    let _by_pid = register(
        &registry,
        "unity",
        18081,
        &[("meshy_dcc_operation_id", "op-2")],
    );

    let entries = local_instance::select_entries(&registry, Some("unity"), None).unwrap();
    let selected = select_registration(&entries, dir.path(), "op-1", Some(4242)).unwrap();

    assert_eq!(selected.instance_id, by_operation.instance_id);
}

#[test]
fn registration_falls_back_to_the_launched_pid() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let file_registry = registry_handle(&registry);
    let mut launched = ServiceEntry::new("unity", "127.0.0.1", 18080);
    // The launch has no sidecar process of its own here, so the row advertises
    // the host pid only. It must be a live pid: the registry prunes rows whose
    // bound host has exited.
    let host_pid = std::process::id();
    launched.pid = None;
    launched.host_pid = Some(host_pid);
    file_registry.register(launched.clone()).unwrap();

    let entries = local_instance::select_entries(&registry, Some("unity"), None).unwrap();
    let selected = select_registration(&entries, dir.path(), "op-unknown", Some(host_pid)).unwrap();

    assert_eq!(selected.instance_id, launched.instance_id);
}

#[test]
fn unbound_and_other_project_neighbours_are_reported_separately() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let project = dir.path().join("MyProject");
    std::fs::create_dir_all(&project).unwrap();
    let other = dir.path().join("Other");
    std::fs::create_dir_all(&other).unwrap();
    register(&registry, "unity", 18080, &[]);
    register(
        &registry,
        "unity",
        18081,
        &[("meshy_dcc_project", &other.display().to_string())],
    );

    let entries = local_instance::select_entries(&registry, Some("unity"), None).unwrap();
    let (unbound, others) = classify_neighbours(&entries, &project);

    assert_eq!(unbound.len(), 1);
    assert_eq!(others.len(), 1);
    assert_eq!(others[0]["project"], other.display().to_string());
}

// ── Guarded stop ───────────────────────────────────────────────────────────

#[test]
fn owned_operation_guard_rejects_unowned_and_mismatched_targets() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    let project = dir.path().join("MyProject");

    let mut operation = LifecycleOperation::new(
        "op-owned",
        "unity",
        &project,
        std::path::Path::new("/opt/unity/Editor/Unity"),
        None,
    );
    operation.launched = true;
    operation.owned = true;
    operation.pid = Some(4242);
    operation.instance_id = Some("11111111-2222-3333-4444-555555555555".to_string());
    store.save(&operation).unwrap();

    let mut adopted = LifecycleOperation::new(
        "op-adopted",
        "unity",
        &project,
        std::path::Path::new("/opt/unity/Editor/Unity"),
        None,
    );
    adopted.launched = false;
    adopted.owned = false;
    store.save(&adopted).unwrap();

    let owned = resolve_owned_operation(&registry, Some("unity"), None, Some("op-owned"))
        .unwrap()
        .unwrap();
    assert_eq!(owned.operation_id, "op-owned");

    assert!(resolve_owned_operation(&registry, Some("unity"), None, Some("op-adopted")).is_err());
    assert!(resolve_owned_operation(&registry, Some("maya"), None, Some("op-owned")).is_err());
    assert!(
        resolve_owned_operation(
            &registry,
            Some("unity"),
            Some("99999999-2222-3333-4444-555555555555"),
            Some("op-owned")
        )
        .is_err()
    );
    assert!(
        resolve_owned_operation(&registry, None, None, None)
            .unwrap()
            .is_none()
    );
}

#[test]
fn owned_operation_guard_rejects_an_operation_without_a_registered_instance() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    let project = dir.path().join("MyProject");

    // Persisted before registration assigns an instance id: there is nothing
    // this operation can stop yet, so a stop must not degrade to an empty or
    // caller-supplied instance segment.
    let mut pending = LifecycleOperation::new(
        "op-pending",
        "unity",
        &project,
        std::path::Path::new("/opt/unity/Editor/Unity"),
        None,
    );
    pending.launched = true;
    pending.owned = true;
    pending.pid = Some(4242);
    store.save(&pending).unwrap();

    let mut blank = pending.clone();
    blank.operation_id = "op-blank".to_string();
    blank.instance_id = Some("   ".to_string());
    store.save(&blank).unwrap();

    assert!(
        resolve_owned_operation(&registry, Some("unity"), None, Some("op-pending")).is_err(),
        "an owned operation with no instance id must not resolve"
    );
    assert!(
        resolve_owned_operation(&registry, Some("unity"), None, Some("op-blank")).is_err(),
        "a blank instance id must not resolve"
    );
}

/// `stop-instance` routes through the operation record, so both routing flags
/// being present must not let the caller's values win over the operation's.
#[test]
fn owned_operation_resolution_yields_the_registered_instance_id() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    let project = dir.path().join("MyProject");

    let mut operation = LifecycleOperation::new(
        "op-owned",
        "unity",
        &project,
        std::path::Path::new("/opt/unity/Editor/Unity"),
        None,
    );
    operation.launched = true;
    operation.owned = true;
    operation.pid = Some(4242);
    operation.instance_id = Some("11111111-2222-3333-4444-555555555555".to_string());
    store.save(&operation).unwrap();

    let resolved = resolve_owned_operation(
        &registry,
        Some("unity"),
        Some("11111111-2222-3333-4444-555555555555"),
        Some("op-owned"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        resolved.instance_id.as_deref(),
        Some("11111111-2222-3333-4444-555555555555")
    );
    assert_eq!(resolved.dcc_type, "unity");

    // A prefix the caller guessed must still resolve to the operation's full
    // id rather than being forwarded verbatim.
    let by_prefix =
        resolve_owned_operation(&registry, Some("unity"), Some("11111111"), Some("op-owned"))
            .unwrap()
            .unwrap();
    assert_eq!(
        by_prefix.instance_id.as_deref(),
        Some("11111111-2222-3333-4444-555555555555")
    );
}

/// R3 R05: the host re-registered under a new id with the same operation id,
/// and the stop could no longer find the recorded instance.
#[test]
fn owned_operation_follows_a_reregistered_instance() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    let mut operation = LifecycleOperation::new(
        "op-owned",
        "unity",
        &dir.path().join("MyProject"),
        std::path::Path::new("/opt/unity/Editor/Unity"),
        None,
    );
    std::fs::create_dir_all(&operation.project).unwrap();
    operation.record_pid(Some(std::process::id()));
    operation.launched = true;
    operation.owned = true;
    operation.instance_id = Some("11111111-2222-3333-4444-555555555555".to_string());
    store.save(&operation).unwrap();
    let _other = register(
        &registry,
        "unity",
        18081,
        &[("meshy_dcc_operation_id", "op-2")],
    );
    let incomplete = register(
        &registry,
        "unity",
        18082,
        &[("meshy_dcc_operation_id", "op-owned")],
    );
    let _ = resolve_owned_operation(&registry, Some("unity"), None, Some("op-owned"));
    assert_eq!(
        store.load("op-owned").unwrap().unwrap().instance_id,
        operation.instance_id
    );
    registry_handle(&registry)
        .deregister(&incomplete.key())
        .unwrap();
    let current = register(
        &registry,
        "unity",
        18080,
        &[
            ("meshy_dcc_operation_id", "op-owned"),
            (
                "meshy_dcc_project",
                &operation.project.display().to_string(),
            ),
        ],
    );

    let resolved = resolve_owned_operation(&registry, Some("unity"), None, Some("op-owned"))
        .unwrap()
        .unwrap();
    let current_id = current.instance_id.to_string();
    assert_eq!(resolved.instance_id.as_deref(), Some(current_id.as_str()));
    assert_eq!(
        store
            .load("op-owned")
            .unwrap()
            .unwrap()
            .instance_id
            .as_deref(),
        Some(current_id.as_str())
    );
}

#[test]
fn operation_summary_is_redacted_and_stable() {
    let operation = LifecycleOperation::new(
        "op-1",
        "unity",
        std::path::Path::new("/work/MyProject"),
        std::path::Path::new("/opt/unity/Editor/Unity"),
        Some("2022.3.10f1".to_string()),
    );

    let summary = operation_summary(&operation);

    assert_eq!(summary["operation_id"], "op-1");
    assert_eq!(summary["dcc_type"], "unity");
    assert_eq!(summary["owned"], false);
    assert!(summary.get("argv").is_none());
}

// ── Plan resolution ordering ───────────────────────────────────────────────

#[tokio::test]
async fn explicit_launch_plan_wins_over_the_project_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let (executable, flag) = noop_executable();
    let project = project_with_plan(dir.path(), "MyProject", &argv_for(&executable, flag));
    let registry = dir.path().join("registry");

    let explicit = dir.path().join("explicit-plan.json");
    let explicit_executable = dir.path().join("ExplicitUnity");
    std::fs::write(&explicit_executable, b"x").unwrap();
    std::fs::write(
        &explicit,
        serde_json::json!({
            "schema_version": 1,
            "dcc_type": "unity",
            "executable": explicit_executable.display().to_string(),
            "argv": [PLACEHOLDER_EXECUTABLE, "-projectPath", PLACEHOLDER_PROJECT],
            "version": "6000.0.1f1",
        })
        .to_string(),
    )
    .unwrap();

    let mut receipt_request = request(&project, &registry, 200);
    receipt_request.dry_run = true;
    let value = start_instance(receipt_request).await.unwrap();
    assert_eq!(value["launch_plan"]["source"], "project_receipt");

    let mut explicit_request = request(&project, &registry, 200);
    explicit_request.dry_run = true;
    explicit_request.launch_plan = Some(explicit);
    let value = start_instance(explicit_request).await.unwrap();

    assert_eq!(value["launch_plan"]["source"], "explicit");
    assert_eq!(value["launch_plan"]["version"], "6000.0.1f1");
}

#[tokio::test]
async fn state_registry_plan_is_used_when_the_project_has_no_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("MyProject");
    std::fs::create_dir_all(&project).unwrap();
    let registry = dir.path().join("registry");
    std::fs::create_dir_all(registry.join(LAUNCH_PLAN_DIR_NAME)).unwrap();
    let executable = dir.path().join("StateUnity");
    std::fs::write(&executable, b"x").unwrap();
    std::fs::write(
        registry.join(LAUNCH_PLAN_DIR_NAME).join("unity.json"),
        serde_json::json!({
            "schema_version": 1,
            "dcc_type": "unity",
            "executable": executable.display().to_string(),
            "argv": [PLACEHOLDER_EXECUTABLE, "-projectPath", PLACEHOLDER_PROJECT],
        })
        .to_string(),
    )
    .unwrap();

    let mut request = request(&project, &registry, 200);
    request.dry_run = true;
    let value = start_instance(request).await.unwrap();

    assert_eq!(value["launch_plan"]["source"], "state_registry");
    assert_eq!(value["launch_plan_source"], serde_json::Value::Null);
}

// ── Metadata helpers ───────────────────────────────────────────────────────

#[test]
fn entry_metadata_prefers_the_namespaced_key() {
    let mut entry = ServiceEntry::new("unity", "127.0.0.1", 18080);
    entry
        .metadata
        .insert("project".to_string(), "  ".to_string());
    entry.metadata.insert(
        "meshy_dcc_project".to_string(),
        "/work/MyProject".to_string(),
    );
    let mut extras: HashMap<String, Value> = HashMap::new();
    extras.insert("project".to_string(), Value::String("/extras".to_string()));
    entry.extras = extras;

    assert_eq!(
        entry_metadata(&entry, PROJECT_METADATA_KEYS),
        Some("/work/MyProject")
    );
    assert_eq!(
        entry_metadata(&entry, &["missing", "project"]),
        Some("/extras")
    );
}

#[test]
fn same_path_compares_canonicalized_paths() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("MyProject");
    std::fs::create_dir_all(&project).unwrap();
    let canonical = std::fs::canonicalize(&project).unwrap();

    assert!(same_path(&project, &canonical));
    assert!(!same_path(&project, &dir.path().join("Other")));
}

/// dcc-cua evaluation: a stop by instance id right after start-instance did not
/// wait for the stop hook, because only an explicit --operation-id did.
#[test]
fn launched_here_follows_the_operation_named_on_the_row() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let store = LifecycleStore::new(&registry);
    let mut operation = LifecycleOperation::new(
        "op-owned",
        "blender",
        &dir.path().join("Project"),
        std::path::Path::new("/opt/blender/blender"),
        None,
    );
    operation.launched = true;
    operation.owned = true;
    store.save(&operation).unwrap();
    let mut unowned = operation.clone();
    unowned.operation_id = "op-adopted".to_string();
    unowned.owned = false;
    store.save(&unowned).unwrap();

    let owned = register(
        &registry,
        "blender",
        18090,
        &[("meshy_dcc_operation_id", "op-owned")],
    );
    let adopted = register(
        &registry,
        "blender",
        18091,
        &[("meshy_dcc_operation_id", "op-adopted")],
    );
    let unknown = register(
        &registry,
        "blender",
        18092,
        &[("meshy_dcc_operation_id", "op-elsewhere")],
    );
    let plain = register(&registry, "blender", 18093, &[]);

    assert!(launched_here(&registry, &owned));
    assert!(!launched_here(&registry, &adopted));
    assert!(!launched_here(&registry, &unknown));
    assert!(!launched_here(&registry, &plain));
}

// ── Starting a host without a project ──────────────────────────────────────

/// A registry launch plan for `dcc` that runs `script` with `/bin/sh -c`.
#[cfg(unix)]
fn host_plan(registry: &Path, dcc: &str, argv_tail: &[&str]) {
    let plans = registry.join(LAUNCH_PLAN_DIR_NAME);
    std::fs::create_dir_all(&plans).unwrap();
    let mut argv = vec![PLACEHOLDER_EXECUTABLE.to_string(), "-c".to_string()];
    argv.extend(argv_tail.iter().map(|token| (*token).to_string()));
    std::fs::write(
        plans.join(format!("{dcc}.json")),
        json!({
            "schema_version": 1,
            "dcc_type": dcc,
            "executable": "/bin/sh",
            "argv": argv,
        })
        .to_string(),
    )
    .unwrap();
}

#[cfg(unix)]
fn host_request(registry: &Path, timeout_ms: u64) -> StartHostRequest {
    StartHostRequest {
        dcc_type: "blender".to_string(),
        registry_dir: registry.to_path_buf(),
        timeout: Duration::from_millis(timeout_ms),
        interval: Duration::from_millis(50),
        installed_at: None,
        processes: HostProcesses::listed_by(|| Some(Vec::new())),
    }
}

/// The started host is recognized by its operation ID only: another
/// instance of the same host that is already live is never taken for it.
#[cfg(unix)]
#[tokio::test]
async fn a_host_starts_without_a_project_and_only_its_own_instance_is_taken() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let marker = dir.path().join("started.txt");
    let script = format!(
        "echo \"$MESHY_DCC_START_OPERATION_ID\" > '{0}'; \
         test -z \"${{MESHY_DCC_START_PROJECT+x}}\" || echo project >> '{0}'",
        marker.display()
    );
    host_plan(&registry, "blender", &[&script]);
    let port = spawn_host_fixture().await;
    // The user's own Blender, already open and ready.
    let other = register(&registry, "blender", port, &[]);

    let watch_registry = registry.clone();
    let watch_marker = marker.clone();
    let started = tokio::spawn(async move {
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(&watch_marker)
                && let Some(operation) = text.lines().next().filter(|line| !line.is_empty())
            {
                return register(
                    &watch_registry,
                    "blender",
                    port,
                    &[("meshy_dcc_operation_id", operation)],
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the host was not started");
    });

    let value = start_host(host_request(&registry, 5_000)).await.unwrap();
    let started = started.await.unwrap();
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["instance_id"], started.instance_id.to_string());
    assert_ne!(value["instance_id"], other.instance_id.to_string());
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().lines().count(),
        1,
        "the host was started with a project"
    );
}

/// Install records the launch plan under the catalog's spelling of the DCC
/// type. A start that spells it another way (hyphens for underscores, other
/// case) still uses that plan, tells the host the plan's spelling (in its
/// environment and for `{dcc_type}` in its argv), and takes its instance
/// however the connector spells the type when it registers.
#[cfg(unix)]
#[tokio::test]
async fn a_host_starts_however_its_type_is_spelled() {
    for (requested, registered) in [
        ("substance3d-painter", "substance3d_painter"),
        ("Substance3D_Painter", "substance3d-painter"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("registry");
        let marker = dir.path().join("started.txt");
        let script = format!(
            "echo \"$MESHY_DCC_START_OPERATION_ID\" > '{0}.tmp'; \
             echo \"$MESHY_DCC_START_DCC_TYPE\" >> '{0}.tmp'; \
             echo \"$1\" >> '{0}.tmp'; mv '{0}.tmp' '{0}'",
            marker.display()
        );
        host_plan(
            &registry,
            "substance3d_painter",
            &[&script, "host", PLACEHOLDER_DCC_TYPE],
        );
        let port = spawn_host_fixture().await;

        let watch_registry = registry.clone();
        let watch_marker = marker.clone();
        let started = tokio::spawn(async move {
            for _ in 0..200 {
                if let Ok(text) = std::fs::read_to_string(&watch_marker)
                    && let Some(operation) = text.lines().next().filter(|line| !line.is_empty())
                {
                    return Some(register(
                        &watch_registry,
                        registered,
                        port,
                        &[("meshy_dcc_operation_id", operation)],
                    ));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            None
        });

        let value = start_host(StartHostRequest {
            dcc_type: requested.to_string(),
            ..host_request(&registry, 5_000)
        })
        .await
        .unwrap();
        assert_eq!(value["ok"], true, "{requested}: {value}");
        let started = started
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{requested}: the host was not started"));
        assert_eq!(value["instance_id"], started.instance_id.to_string());
        let told = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(
            told.lines().skip(1).collect::<Vec<_>>(),
            ["substance3d_painter", "substance3d_painter"],
            "{requested}: the host was told another spelling"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_host_that_never_registers_times_out_and_reports_its_process() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    host_plan(&registry, "blender", &["exit 0"]);
    let other = spawn_host_fixture().await;
    register(&registry, "blender", other, &[]);

    let value = start_host(host_request(&registry, 400)).await.unwrap();
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["blocking_state"], "timeout");
    assert!(value["pid"].as_u64().is_some(), "{value}");
    assert_eq!(value["instance_id"], Value::Null);
}

#[cfg(unix)]
#[tokio::test]
async fn a_host_without_a_project_free_plan_is_not_started() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let value = start_host(host_request(&registry, 400)).await.unwrap();
    assert_eq!(value["ok"], false);
    assert_eq!(value["blocking_state"], "launch_plan_missing");

    let marker = dir.path().join("started.txt");
    let script = format!("touch '{}'", marker.display());
    host_plan(&registry, "blender", &[&script, PLACEHOLDER_PROJECT]);
    let value = start_host(host_request(&registry, 400)).await.unwrap();
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["blocking_state"], "invalid_launch_plan");
    assert!(!marker.exists(), "a plan that needs a project was started");
}

/// A start that waits past its deadline for another start of the same host
/// times out and starts nothing.
#[cfg(unix)]
#[tokio::test]
async fn a_start_that_waits_out_its_deadline_on_the_host_lock_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let marker = dir.path().join("starts.txt");
    let script = format!("echo started >> '{}'", marker.display());
    host_plan(&registry, "blender", &[&script]);

    // A start that holds the lock while it waits for its host to register.
    let first = tokio::spawn(start_host(host_request(&registry, 1_500)));
    for _ in 0..100 {
        if marker.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(marker.exists(), "the first start did not start its host");

    let second = start_host(host_request(&registry, 300)).await.unwrap();
    assert_eq!(second["ok"], false, "{second}");
    assert_eq!(second["blocking_state"], "timeout");
    assert_eq!(second["pid"], Value::Null, "{second}");

    let first = first.await.unwrap().unwrap();
    assert_eq!(first["blocking_state"], "timeout", "{first}");
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().lines().count(),
        1,
        "the second start started a host"
    );
}

#[test]
fn a_host_gets_the_display_of_the_session_only_when_there_is_none() {
    let session = || {
        [("DISPLAY", ":1"), ("LANG", "C")]
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .into()
    };
    assert_eq!(
        display_of_the_session(|_| false, session),
        [("DISPLAY".to_string(), ":1".to_string())]
    );
    assert!(display_of_the_session(|name| name == "WAYLAND_DISPLAY", session).is_empty());
}

/// A host that is a file of its own, whose launch plan passes `args`. It
/// notes that it was started.
#[cfg(unix)]
struct OpenHost {
    dir: tempfile::TempDir,
    registry: PathBuf,
    executable: PathBuf,
    /// The processes the start sees.
    running: std::sync::Arc<std::sync::Mutex<Option<Vec<HostProcess>>>>,
}

#[cfg(unix)]
impl OpenHost {
    fn new(args: &[&str]) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("registry");
        let executable = dir.path().join("blender");
        std::fs::write(
            &executable,
            format!("#!/bin/sh\ntouch '{}/started'\n", dir.path().display()),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut argv = vec![PLACEHOLDER_EXECUTABLE];
        argv.extend(args);
        let plans = registry.join(LAUNCH_PLAN_DIR_NAME);
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(
            plans.join("blender.json"),
            json!({"dcc_type": "blender", "executable": executable, "argv": argv}).to_string(),
        )
        .unwrap();
        Self {
            dir,
            registry,
            executable,
            running: std::sync::Arc::default(),
        }
    }

    /// The user's own copy, started `age` ago; this process stands in for it.
    fn open(&self, age: Duration) {
        *self.running.lock().unwrap() = Some(vec![HostProcess {
            pid: std::process::id(),
            executable: self.executable.clone(),
            command: vec![self.executable.display().to_string()],
            started_at: std::time::SystemTime::now() - age,
        }]);
    }

    /// A start whose connector was installed a minute and a half ago.
    fn request(&self, timeout_ms: u64) -> StartHostRequest {
        let running = self.running.clone();
        StartHostRequest {
            installed_at: Some(std::time::SystemTime::now() - Duration::from_secs(90)),
            processes: HostProcesses::listed_by(move || running.lock().unwrap().clone()),
            ..host_request(&self.registry, timeout_ms)
        }
    }

    /// Whether the host was started, waiting a moment for it to run.
    async fn started(&self) -> bool {
        for _ in 0..50 {
            if self.dir.path().join("started").exists() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }
}

/// A host that was open before its connector was installed, or that has been
/// open for a minute without connecting, is not started a second time.
#[cfg(unix)]
#[tokio::test]
async fn a_host_that_is_open_without_its_connector_is_not_started_again() {
    for age in [Duration::from_secs(3600), Duration::from_secs(70)] {
        let host = OpenHost::new(&[]);
        host.open(age);
        let value = start_host(host.request(2_000)).await.unwrap();
        assert_eq!(value["ok"], false, "{value}");
        assert_eq!(value["blocking_state"], "restart_required", "{value}");
        assert!(value.get("pid").is_none(), "{value}");
        assert!(!host.started().await, "a second copy was started");
    }
}

/// A host the user opened a moment ago is waited for, and its instance is
/// the one reported.
#[cfg(unix)]
#[tokio::test]
async fn a_host_that_is_still_loading_is_waited_for() {
    let host = OpenHost::new(&[]);
    host.open(Duration::from_secs(5));
    let port = spawn_host_fixture().await;
    let registry = host.registry.clone();
    let connecting = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        register_with_process(&registry, "blender", port, &[], Some(std::process::id()))
    });
    let value = start_host(host.request(5_000)).await.unwrap();
    let entry = connecting.await.unwrap();
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["instance_id"], entry.instance_id.to_string());
    assert!(!host.started().await, "a second copy was started");
}

/// Two copies the user opened have both registered: neither is picked for
/// them.
#[cfg(unix)]
#[tokio::test]
async fn one_of_several_open_hosts_is_never_picked() {
    let host = OpenHost::new(&[]);
    host.open(Duration::from_secs(5));
    let mut second = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    {
        let mut running = host.running.lock().unwrap();
        let running = running.as_mut().unwrap();
        running.push(HostProcess {
            pid: second.id(),
            ..running[0].clone()
        });
    }
    let port = spawn_host_fixture().await;
    for pid in [std::process::id(), second.id()] {
        register_with_process(&host.registry, "blender", port, &[], Some(pid));
    }
    let value = start_host(host.request(2_000)).await.unwrap();
    let _ = second.kill();
    let _ = second.wait();
    assert_eq!(value["blocking_state"], "ambiguous_reuse", "{value}");
    assert_eq!(value["instance_id"], Value::Null, "{value}");
    assert!(!host.started().await, "another copy was started");
}

/// The user closes the host while it is waited for: it is started then.
#[cfg(unix)]
#[tokio::test]
async fn a_host_that_closes_while_it_is_waited_for_is_started() {
    let host = OpenHost::new(&[]);
    host.open(Duration::from_secs(5));
    let start = tokio::spawn(start_host(host.request(2_000)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!host.dir.path().join("started").exists());
    *host.running.lock().unwrap() = Some(Vec::new());
    assert!(host.started().await);
    let value = start.await.unwrap().unwrap();
    assert_eq!(value["blocking_state"], "timeout", "{value}");
}

/// Processes that cannot be listed, and a plan whose host connects only when
/// Meshy DCC starts it, do not hold a start up.
#[cfg(unix)]
#[tokio::test]
async fn a_start_goes_on_when_an_open_host_is_unknown_or_does_not_matter() {
    let unknown = OpenHost::new(&[]);
    let scripted = OpenHost::new(&["-script", "/bridge.py"]);
    scripted.open(Duration::from_secs(3600));
    for host in [unknown, scripted] {
        let value = start_host(host.request(300)).await.unwrap();
        assert_eq!(value["blocking_state"], "timeout", "{value}");
        assert!(host.started().await, "the host was not started");
    }
}
