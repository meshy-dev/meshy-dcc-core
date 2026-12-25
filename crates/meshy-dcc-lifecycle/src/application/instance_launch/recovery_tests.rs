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
    if std::env::var_os(OPERATION_ID_ENV).is_some() {
        std::thread::sleep(Duration::from_secs(60));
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

    async fn stop(&self, discard_unsaved: bool) -> anyhow::Result<Option<Value>> {
        let id = &self.operation.operation_id;
        stop_unregistered_launch(&self.registry, id, None, discard_unsaved).await
    }

    async fn refusal(&self, discard_unsaved: bool) -> Refusal {
        self.stop(discard_unsaved)
            .await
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

impl Drop for Launched {
    fn drop(&mut self) {
        // Only while it is provably the host this fixture started.
        let id = self.report["operation_id"].as_str().unwrap();
        let pid = self.report["pid"].as_u64().unwrap() as u32;
        if observe_running_process(pid, OPERATION_ID_ENV)
            .is_some_and(|host| host.variable == ProcessVariable::Value(id.into()))
        {
            let _ = meshy_dcc_gateway_ensure::stop_process(pid);
        }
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

fn step_ids(recovery: &Value) -> Vec<&str> {
    let steps = recovery["next_steps"].as_array().unwrap();
    steps
        .iter()
        .map(|step| step["id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn an_unregistered_host_closes_only_after_the_user_gives_up_unsaved_work() {
    let launched = Launched::start().await;
    let recovery = &launched.report["recovery"];
    assert_eq!(launched.report["blocking_state"], "timeout");
    assert_eq!(recovery["state"], "awaiting_registration", "{recovery}");
    assert_eq!(recovery["unsaved_work"], "unknown");
    assert_eq!(recovery["can_close"], true);
    assert_eq!(
        step_ids(recovery),
        [
            "wait_for_registration",
            "close_in_app",
            "close_discarding_unsaved"
        ]
    );
    assert_eq!(recovery["next_steps"][2]["requires_consent"], true);

    let refusal = launched.refusal(false).await;
    assert_eq!(refusal.reason, "unsaved_state_unknown");
    assert_eq!(
        refusal.details.unwrap()["recovery"]["state"],
        "awaiting_registration"
    );
    assert!(launched.host_runs());

    // Starting the project again waits for the same host.
    let retry = start_instance(request(launched.root.path())).await.unwrap();
    assert_eq!(retry["launched"], false, "{retry}");
    assert_eq!(
        retry["recovery"]["operation_id"],
        launched.operation.operation_id
    );

    let closed = launched.stop(true).await.unwrap().unwrap();
    assert_eq!(closed["ok"], true, "{closed}");
    assert_eq!(closed["exited"], true);
    assert_eq!(closed["terminated"], true);
    assert!(!launched.host_runs());

    // Repeating the request after a lost reply stops nothing else.
    let repeated = launched.stop(true).await.unwrap().unwrap();
    assert_eq!(repeated["exited"], true);
    assert_eq!(repeated["terminated"], false);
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

    let report = launched.stop(true).await.unwrap().unwrap();
    assert_eq!(report["terminated"], false, "{report}");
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
        assert_eq!(step_ids(&recovery), ["close_in_app"]);
        let refusal = launched.refusal(true).await;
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
    meshy_dcc_gateway_ensure::stop_process(launched.operation.pid.unwrap()).unwrap();
    for _ in 0..100 {
        if !launched.host_runs() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let recovery = launch_recovery(&launched.registry, &launched.operation).unwrap();
    assert_eq!(recovery["state"], "exited", "{recovery}");
    assert_eq!(recovery["reason"], Value::Null);
    assert_eq!(step_ids(&recovery), ["start_again"]);
    // Nothing is left to lose, so no consent is needed to learn that.
    let report = launched.stop(false).await.unwrap().unwrap();
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["terminated"], false);
}

#[tokio::test]
async fn a_late_registration_goes_through_the_guarded_stop() {
    let launched = Launched::start().await;
    let (_registry, entry) = launched.register(18080, &launched.operation.project);
    let recovery = launch_recovery(&launched.registry, &launched.operation).unwrap();
    assert_eq!(recovery["state"], "registered", "{recovery}");
    assert_eq!(recovery["instance_id"], entry.instance_id.to_string());

    // The instance can be asked about unsaved work, so it is not terminated.
    assert!(launched.stop(true).await.unwrap().is_none());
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
    let refusal = launched.refusal(true).await;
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
    assert_eq!(launched.refusal(true).await.reason, "launch_in_progress");
    assert!(launched.host_runs());
    drop(lock);
}
