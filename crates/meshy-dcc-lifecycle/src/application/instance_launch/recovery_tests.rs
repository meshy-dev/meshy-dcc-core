//! Recovery of launches whose host never registered. The host is this test
//! binary running [`fake_host_that_never_registers`].

use super::*;
use crate::application::instance_launch::{
    LifecycleStore, resolve_owned_operation, start_instance,
};
use crate::domain::start_instance::{
    Invocation, LAUNCH_PLAN_DIR_NAME, StartInstanceRequest, unix_now_secs,
};
use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use std::path::PathBuf;
use std::time::Duration;

/// Does nothing unless a launch started this process.
#[test]
fn fake_host_that_never_registers() {
    if let Some(project) = std::env::var_os("MESHY_DCC_START_PROJECT") {
        for _ in 0..300 {
            if !Path::new(&project).exists() || Path::new(&project).join("finish").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// A project whose host launched, timed out on registration and still runs.
struct Launched {
    root: tempfile::TempDir,
    registry: PathBuf,
    operation: LifecycleOperation,
    report: Value,
}

impl Launched {
    async fn start() -> Self {
        Self::with_host("fake_host_that_never_registers").await
    }

    async fn with_host(host: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("registry");
        std::fs::create_dir_all(root.path().join("project")).unwrap();
        let plans = registry.join(LAUNCH_PLAN_DIR_NAME);
        std::fs::create_dir_all(&plans).unwrap();
        let plan = json!({
            "schema_version": 1,
            "dcc_type": "fixture",
            "executable": std::env::current_exe().unwrap(),
            "argv": [
                "{executable}",
                "--exact",
                format!("application::instance_launch::recovery::tests::{host}"),
            ],
        });
        std::fs::write(plans.join("fixture.json"), plan.to_string()).unwrap();
        let report = start_instance(request(root.path())).await.unwrap();
        assert_eq!(report["launched"], true, "{report}");
        let operation = LifecycleStore::new(&registry)
            .load(report["operation_id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        Self {
            root,
            registry,
            operation,
            report,
        }
    }

    fn store(&self) -> LifecycleStore {
        LifecycleStore::new(&self.registry)
    }

    /// Record a changed copy of the launch and return its live state.
    fn change(&mut self, change: impl FnOnce(&mut LifecycleOperation)) -> Value {
        change(&mut self.operation);
        self.store().save(&self.operation).unwrap();
        launch_recovery(&self.registry, &self.operation).unwrap()
    }

    fn refusal(&self) -> Refusal {
        resolve_owned_operation(
            &self.registry,
            None,
            None,
            Some(&self.operation.operation_id),
        )
        .unwrap_err()
        .downcast()
        .unwrap()
    }

    fn host_runs(&self) -> bool {
        let pid = self.report["pid"].as_u64().unwrap() as u32;
        super::super::running_process_started_at(pid).is_some()
    }

    fn register(&self, port: u16, project: &Path) -> (FileRegistry, ServiceEntry) {
        let registry = FileRegistry::new(&self.registry).unwrap();
        let mut entry = ServiceEntry::new("fixture", "127.0.0.1", port);
        entry.host_pid = self.operation.pid;
        for (key, value) in [
            (
                "meshy_dcc_operation_id",
                self.operation.operation_id.clone(),
            ),
            ("meshy_dcc_project", project.display().to_string()),
        ] {
            entry.metadata.insert(key.into(), value);
        }
        registry.register(entry.clone()).unwrap();
        (registry, entry)
    }
}

fn request(root: &Path) -> StartInstanceRequest {
    StartInstanceRequest {
        dcc_type: "fixture".into(),
        project: root.join("project"),
        launch_plan: None,
        version: None,
        wait_ready: false,
        timeout: Duration::from_millis(500),
        interval: Duration::from_millis(50),
        required: Vec::new(),
        authorized: true,
        dry_run: false,
        registry_dir: root.join("registry"),
        instance_id: None,
        invocation: Invocation::default(),
    }
}

#[tokio::test]
async fn recovery_observes_without_replaying_or_offering_to_terminate_the_host() {
    let launched = Launched::start().await;
    let recovery = &launched.report["recovery"];
    assert_eq!(launched.report["blocking_state"], "timeout");
    assert_eq!(launched.report["next_action"]["id"], "check_running_host");
    assert_eq!(recovery["state"], "awaiting_registration", "{recovery}");
    assert_eq!(recovery["unsaved_work"], "unknown");
    assert_eq!(recovery["can_close"], false);
    let text = recovery.to_string();
    assert!(!text.contains("discard"));
    assert!(!text.contains("start-instance"));
    assert!(!text.contains(&launched.root.path().display().to_string()));
    let refusal = launched.refusal();
    assert_eq!(refusal.reason, "unsaved_state_unknown");
    assert_eq!(refusal.details.unwrap()["recovery"], *recovery);

    let retry = start_instance(request(launched.root.path())).await.unwrap();
    assert_eq!(retry["launched"], false, "{retry}");
    assert_eq!(
        retry["recovery"]["operation_id"],
        launched.operation.operation_id
    );
    assert_eq!(retry["next_action"]["id"], "check_running_host");
    assert!(launched.host_runs());
}

#[tokio::test]
async fn recovery_does_not_create_or_repair_a_registry() {
    let launched = Launched::start().await;
    let missing = launched.root.path().join("empty-registry");
    let _ = launch_recovery(&missing, &launched.operation);
    assert!(!missing.exists());
    let file = launched.registry.join("services.json");
    std::fs::write(&file, "invalid").unwrap();
    let state = launch_recovery(&launched.registry, &launched.operation).unwrap();
    assert_eq!(state["state"], "ownership_unverified");
    assert_eq!(std::fs::read_to_string(file).unwrap(), "invalid");
}

#[tokio::test]
async fn a_row_needs_the_same_host_marker_project_and_process() {
    let launched = Launched::start().await;
    let (registry, original) = launched.register(18080, &launched.operation.project);
    for field in ["host_pid", "marker", "project", "conflict"] {
        let mut entry = original.clone();
        match field {
            "host_pid" => entry.host_pid = Some(std::process::id()),
            "marker" => {
                entry.metadata.remove("meshy_dcc_operation_id");
            }
            "project" => {
                entry.metadata.remove("meshy_dcc_project");
            }
            "conflict" => {
                entry.metadata.insert("operation_id".into(), "other".into());
            }
            _ => unreachable!(),
        }
        registry.register(entry).unwrap();
        let state = launch_recovery(&launched.registry, &launched.operation).unwrap();
        assert_eq!(state["state"], "ownership_unverified", "{field}: {state}");
        assert_eq!(launched.refusal().reason, "launch_ownership_unverified");
        assert!(
            launched
                .store()
                .load(&launched.operation.operation_id)
                .unwrap()
                .unwrap()
                .instance_id
                .is_none()
        );
    }
    registry.register(original.clone()).unwrap();
    let mut another = original;
    another.instance_id = uuid::Uuid::new_v4();
    another.port = 18081;
    registry.register(another).unwrap();
    let state = launch_recovery(&launched.registry, &launched.operation).unwrap();
    assert_eq!(state["reason"], "ambiguous_instance");
    assert_eq!(launched.refusal().reason, "ambiguous_instance");
    assert!(launched.host_runs());
}

#[tokio::test]
async fn a_reused_pid_is_never_stopped() {
    let mut launched = Launched::start().await;
    // Recorded long before the process now holding the pid started.
    let recovery = launched.change(|operation| {
        operation.created_at_unix = 1;
        operation.pid_recorded_at_unix = Some(1);
    });
    assert_eq!(recovery["state"], "exited", "{recovery}");
    assert_eq!(recovery["reason"], "pid_reused");
    assert_eq!(recovery["can_close"], false);

    let (_registry, _) = launched.register(18080, &launched.operation.project);
    assert_eq!(launched.refusal().reason, "launch_ownership_unverified");
    assert!(launched.host_runs());
}

/// Every piece of evidence is needed: with one changed, the process that
/// still holds the recorded pid is left alone.
#[tokio::test]
async fn a_process_that_does_not_match_the_whole_launch_is_never_stopped() {
    let mut launched = Launched::start().await;
    let original = launched.operation.clone();
    let foreign_id = uuid::Uuid::new_v4().to_string();
    type Change = Box<dyn FnOnce(&mut LifecycleOperation)>;
    let cases: [(&str, Change); 4] = [
        (
            "executable_changed",
            Box::new(|operation| operation.executable = "/fixture/other-app".into()),
        ),
        (
            "launch_marker_mismatch",
            Box::new(move |operation| operation.operation_id = foreign_id),
        ),
        (
            "start_time_mismatch",
            Box::new(|operation| {
                operation.created_at_unix = unix_now_secs() + 3600;
                operation.pid_recorded_at_unix = Some(operation.created_at_unix);
            }),
        ),
        (
            "pid_not_recorded",
            Box::new(|operation| operation.pid = None),
        ),
    ];
    for (reason, change) in cases {
        launched.operation = original.clone();
        let recovery = launched.change(change);
        assert_eq!(recovery["state"], "ownership_unverified", "{recovery}");
        assert_eq!(recovery["reason"], reason);
        assert_eq!(recovery["can_close"], false);
        assert!(!recovery.to_string().contains("discard"));
        let refusal = launched.refusal();
        assert_eq!(refusal.reason, "launch_ownership_unverified", "{reason}");
        assert!(launched.host_runs(), "{reason}");
    }
}

#[test]
fn evidence_that_cannot_be_read_does_not_prove_ownership() {
    let executable = std::env::current_exe().unwrap();
    let mut operation =
        LifecycleOperation::new("launch", "fixture", Path::new("/p"), &executable, None);
    operation.record_pid(Some(std::process::id()));
    let now = unix_now_secs();
    let exe = Some(executable.as_path());
    for (reason, start, path, marker) in [
        ("start_time_unreadable", 0, exe, Some(true)),
        ("executable_unreadable", now, None, Some(true)),
        ("launch_marker_unreadable", now, exe, None),
    ] {
        assert_eq!(
            match_process(&operation, start, path, marker),
            LaunchState::Unverified { reason }
        );
    }
}

#[tokio::test]
async fn a_host_that_already_exited_is_reported_without_a_signal() {
    let launched = Launched::start().await;
    std::fs::write(launched.operation.project.join("finish"), b"").unwrap();
    for _ in 0..100 {
        if !launched.host_runs() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let recovery = launch_recovery(&launched.registry, &launched.operation).unwrap();
    assert_eq!(recovery["state"], "exited", "{recovery}");
    assert_eq!(recovery["reason"], Value::Null);
    assert_eq!(recovery["can_close"], false);
    assert_eq!(launched.refusal().reason, "launch_ownership_unverified");
}

#[tokio::test]
async fn a_late_registration_goes_through_the_guarded_stop() {
    let launched = Launched::start().await;
    let (registry, mut entry) = launched.register(18080, &launched.operation.project);
    let recovery = launch_recovery(&launched.registry, &launched.operation).unwrap();
    assert_eq!(recovery["state"], "registered", "{recovery}");
    assert_eq!(recovery["instance_id"], entry.instance_id.to_string());

    // The instance can be asked about unsaved work, so it is not terminated.
    let mut inventory =
        json!({"instances": [local_instance::instance_to_value(entry.clone()).unwrap()]});
    super::super::project_list_launch_ownership(Some(&launched.registry), &mut inventory);
    assert_eq!(
        inventory["instances"][0]["launch"]["operation_id"],
        launched.operation.operation_id
    );
    assert!(
        launched
            .store()
            .load(&launched.operation.operation_id)
            .unwrap()
            .unwrap()
            .instance_id
            .is_none()
    );
    assert!(launched.host_runs());
    let id = &launched.operation.operation_id;
    let claimed = resolve_owned_operation(&launched.registry, None, None, Some(id))
        .unwrap()
        .unwrap();
    assert_eq!(claimed.instance_id, Some(entry.instance_id.to_string()));

    // Resolve again at dispatch, then let the connector decide. Only this
    // instance receives the callback and it must preserve unsaved work.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/stop", listener.local_addr().unwrap());
    entry.metadata.insert("safe_stop_url".into(), url);
    registry.register(entry.clone()).unwrap();
    let expected = entry.instance_id.to_string();
    let app = axum::Router::new().route(
        "/stop",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
            assert_eq!(body["instance_id"], expected);
            assert_eq!(body["discard_unsaved"], false);
            axum::Json(json!({"stopping": true}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let stop = crate::domain::rest::StopInstanceRequest {
        dcc_type: "fixture".into(),
        instance_id: entry.instance_id.to_string(),
        expected_owner: None,
        expected_session: None,
        operation_id: Some(id.clone()),
        discard_unsaved: false,
    };
    let accepted = crate::application::local_control::stop_instance_with_tracking(
        launched.registry.clone(),
        stop.clone(),
    )
    .await
    .unwrap();
    assert_eq!(accepted["stop_scope"], "owned_operation");
    assert!(launched.host_runs());
    entry.host_pid = Some(std::process::id());
    registry.register(entry).unwrap();
    assert!(
        crate::application::local_control::stop_instance_local(launched.registry.clone(), stop,)
            .await
            .is_err()
    );
    server.abort();
}

#[tokio::test]
async fn a_host_registered_for_another_project_is_neither_claimed_nor_stopped() {
    let launched = Launched::start().await;
    let other = launched.root.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let (_registry, _) = launched.register(18080, &other);
    let refusal = launched.refusal();
    assert_eq!(refusal.reason, "launch_ownership_unverified");
    let details = refusal.details.unwrap();
    assert_eq!(details["recovery"]["reason"], "registration_conflict");
    let id = &launched.operation.operation_id;
    assert!(resolve_owned_operation(&launched.registry, None, None, Some(id)).is_err());
    assert!(launched.host_runs());
}

#[tokio::test]
async fn a_host_is_not_closed_while_a_start_still_waits_for_it() {
    let launched = Launched::start().await;
    let lock = crate::application::instance_launch::project_lock(
        &launched.registry,
        "fixture",
        &launched.operation.project,
    )
    .await
    .unwrap();
    let (_registry, _) = launched.register(18080, &launched.operation.project);
    assert_eq!(launched.refusal().reason, "launch_in_progress");
    assert!(launched.host_runs());
    drop(lock);
}

#[tokio::test]
async fn reuse_claims_a_verified_late_row_but_does_not_weaken_discard_checks() {
    let launched = Launched::start().await;
    let (registry, mut entry) = launched.register(18080, &launched.operation.project);
    let retry = start_instance(request(launched.root.path())).await.unwrap();
    assert_eq!(retry["reused"], true, "{retry}");
    assert_eq!(retry["owned"], true);
    assert_eq!(
        retry["converged_on_operation_id"],
        launched.operation.operation_id
    );
    let mut bound = launched
        .store()
        .load(&launched.operation.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(bound.instance_id, Some(entry.instance_id.to_string()));
    let stop = crate::domain::rest::StopInstanceRequest {
        dcc_type: "fixture".into(),
        instance_id: entry.instance_id.to_string(),
        expected_owner: None,
        expected_session: None,
        operation_id: Some(bound.operation_id.clone()),
        discard_unsaved: true,
    };
    entry.metadata.insert(
        "safe_stop_url".into(),
        "https://example.invalid/stop".into(),
    );
    registry.register(entry.clone()).unwrap();
    let refuse = |request| {
        crate::application::local_control::stop_instance_local(launched.registry.clone(), request)
    };
    assert!(
        refuse(stop.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("loopback")
    );
    entry
        .metadata
        .insert("safe_stop_url".into(), "http://127.0.0.1:1/stop".into());
    registry.register(entry).unwrap();
    bound.executable = launched.root.path().join("other-app");
    launched.store().save(&bound).unwrap();
    assert!(
        refuse(stop)
            .await
            .unwrap_err()
            .to_string()
            .contains("save and close")
    );
    assert!(launched.host_runs());
}

#[test]
fn restart_advice_uses_the_open_host_rules_only_for_an_interactive_launch() {
    let temp = tempfile::tempdir().unwrap();
    let plans = temp.path().join(LAUNCH_PLAN_DIR_NAME);
    std::fs::create_dir_all(&plans).unwrap();
    let executable = std::env::current_exe().unwrap();
    let mut document = json!({
        "schema_version": 1,
        "dcc_type": "fixture",
        "executable": executable,
        "argv": ["{executable}"],
    });
    let file = plans.join("fixture.json");
    std::fs::write(&file, document.to_string()).unwrap();
    let now = std::time::SystemTime::now();
    let mut host = super::super::HostProcess {
        pid: std::process::id(),
        command: vec![executable.display().to_string()],
        executable,
        started_at: now,
    };
    let state = |host: &HostProcess| registration_wait(temp.path(), "fixture", host, now);
    assert_eq!(state(&host), LaunchState::AwaitingRegistration);
    host.started_at = now - super::super::running::HOST_LOADING_TIME;
    assert_eq!(state(&host), LaunchState::RestartRequired);
    host.command.push("--background".into());
    assert_eq!(state(&host), LaunchState::AwaitingRegistration);
    host.command.pop();
    document["argv"] = json!(["{executable}", "--script"]);
    std::fs::write(file, document.to_string()).unwrap();
    assert_eq!(state(&host), LaunchState::AwaitingRegistration);
}

#[test]
fn fake_sidecar() {
    let Some(project) = std::env::var_os("MESHY_DCC_START_PROJECT") else {
        return;
    };
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("application::instance_launch::recovery::tests::fake_host_that_never_registers")
        .spawn()
        .unwrap();
    std::fs::write(Path::new(&project).join("child"), child.id().to_string()).unwrap();
    child.wait().unwrap();
}

#[tokio::test]
async fn a_launched_sidecar_can_only_stop_its_own_verified_child() {
    let launched = Launched::with_host("fake_sidecar").await;
    let project = &launched.operation.project;
    let file = project.join("child");
    for _ in 0..100 {
        if file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let child = std::fs::read_to_string(file).unwrap().parse().unwrap();
    let (registry, mut entry) = launched.register(18080, project);
    entry.pid = launched.operation.pid;
    entry.host_pid = Some(child);
    registry.register(entry.clone()).unwrap();
    let id = &launched.operation.operation_id;
    let target = resolve_owned_operation(&launched.registry, None, None, Some(id))
        .unwrap()
        .unwrap();
    super::super::verify_stop_target(&launched.registry, &target, &entry, true).unwrap();
    let mut list =
        json!({"instances": [local_instance::instance_to_value(entry.clone()).unwrap()]});
    super::super::project_list_launch_ownership(Some(&launched.registry), &mut list);
    assert_eq!(list["instances"][0]["launch"]["operation_id"], *id);
    entry.host_pid = Some(std::process::id());
    registry.register(entry.clone()).unwrap();
    assert_eq!(launched.refusal().reason, "launch_ownership_unverified");
    assert!(super::super::verify_stop_target(&launched.registry, &target, &entry, true).is_err());
    std::fs::write(project.join("finish"), b"").unwrap();
}

#[tokio::test]
async fn a_verified_host_can_recover_after_the_controller_died_before_timeout() {
    let mut launched = Launched::start().await;
    launched.change(|operation| operation.blocking_state = None);
    let (_rows, entry) = launched.register(18080, &launched.operation.project);
    let id = &launched.operation.operation_id;
    let target = resolve_owned_operation(&launched.registry, None, None, Some(id))
        .unwrap()
        .unwrap();
    assert_eq!(target.instance_id, Some(entry.instance_id.to_string()));
}

#[tokio::test]
async fn restart_for_an_owned_reuse_suggests_the_original_launch_id() {
    let launched = Launched::start().await;
    let (registry, mut entry) = launched.register(18080, &launched.operation.project);
    entry
        .metadata
        .insert("restart_required".into(), "true".into());
    registry.register(entry).unwrap();
    let retry = start_instance(request(launched.root.path())).await.unwrap();
    assert_eq!(retry["reason"], "host_restart_required");
    let command = retry["next_action"]["command"].as_array().unwrap();
    assert_eq!(command.last().unwrap(), &launched.operation.operation_id);
    assert_ne!(retry["operation_id"], launched.operation.operation_id);
}
