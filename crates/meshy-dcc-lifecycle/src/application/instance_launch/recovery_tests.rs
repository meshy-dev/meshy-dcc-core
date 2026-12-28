//! Recovery of launches whose host never registered. The host is this test
//! binary running [`fake_host_that_never_registers`].

use super::*;
use crate::application::instance_launch::{resolve_owned_operation, start_instance};
use crate::domain::start_instance::{LAUNCH_PLAN_DIR_NAME, StartInstanceRequest, unix_now_secs};
use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use std::path::PathBuf;

/// Does nothing unless a launch started this process.
#[test]
fn fake_host_that_never_registers() {
    if let Some(project) = std::env::var_os("MESHY_DCC_START_PROJECT") {
        for _ in 0..300 {
            if !Path::new(&project).exists() {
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
                "application::instance_launch::recovery::tests::fake_host_that_never_registers",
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
        resolve_owned_operation(&self.registry, None, None, Some(&self.operation.operation_id))
            .unwrap_err()
            .downcast()
            .unwrap()
    }

    fn host_runs(&self) -> bool {
        let pid = self.report["pid"].as_u64().unwrap() as u32;
        observe_running_process(pid, OPERATION_ID_ENV).is_some()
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
    assert_eq!(retry["recovery"]["operation_id"], launched.operation.operation_id);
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
            "marker" => { entry.metadata.remove("meshy_dcc_operation_id"); }
            "project" => { entry.metadata.remove("meshy_dcc_project"); }
            "conflict" => { entry.metadata.insert("operation_id".into(), "other".into()); }
            _ => unreachable!(),
        }
        registry.register(entry).unwrap();
        let state = launch_recovery(&launched.registry, &launched.operation).unwrap();
        assert_eq!(state["state"], "ownership_unverified", "{field}: {state}");
        assert_eq!(launched.refusal().reason, "launch_ownership_unverified");
        assert!(launched.store().load(&launched.operation.operation_id).unwrap().unwrap().instance_id.is_none());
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
    let operation = LifecycleOperation::new(
        "launch",
        "fixture",
        Path::new("/p"),
        Path::new("/app"),
        None,
    );
    let host = RunningProcess {
        started_at: Some(std::time::SystemTime::now()),
        executable: Some("/app".into()),
        variable: ProcessVariable::Value("launch".into()),
    };
    assert_eq!(
        match_process(&operation, &host),
        LaunchState::AwaitingRegistration
    );
    for (reason, process) in [
        (
            "start_time_unreadable",
            RunningProcess {
                started_at: None,
                ..host.clone()
            },
        ),
        (
            "executable_unreadable",
            RunningProcess {
                executable: None,
                ..host.clone()
            },
        ),
        (
            "launch_marker_unreadable",
            RunningProcess {
                variable: ProcessVariable::Unreadable,
                ..host.clone()
            },
        ),
    ] {
        assert_eq!(
            match_process(&operation, &process),
            LaunchState::Unverified { reason }
        );
    }
}

#[tokio::test]
async fn a_host_that_already_exited_is_reported_without_a_signal() {
    let launched = Launched::start().await;
    std::fs::remove_dir(&launched.operation.project).unwrap();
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
    let (_registry, entry) = launched.register(18080, &launched.operation.project);
    let recovery = launch_recovery(&launched.registry, &launched.operation).unwrap();
    assert_eq!(recovery["state"], "registered", "{recovery}");
    assert_eq!(recovery["instance_id"], entry.instance_id.to_string());

    // The instance can be asked about unsaved work, so it is not terminated.
    let mut inventory = json!({"instances": [local_instance::instance_to_value(entry.clone()).unwrap()]});
    super::super::project_list_launch_ownership(Some(&launched.registry), &mut inventory);
    assert_eq!(inventory["instances"][0]["launch"]["operation_id"], launched.operation.operation_id);
    assert!(launched.store().load(&launched.operation.operation_id).unwrap().unwrap().instance_id.is_none());
    assert!(launched.host_runs());
    let id = &launched.operation.operation_id;
    let claimed = resolve_owned_operation(&launched.registry, None, None, Some(id))
        .unwrap()
        .unwrap();
    assert_eq!(claimed.instance_id, Some(entry.instance_id.to_string()));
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
