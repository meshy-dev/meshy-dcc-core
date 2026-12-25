//! Importing into a host that is already open but has no instance.

use super::super::types::{HostProcess, HostProcesses, HostRunState};
use super::*;

/// A gateway with a Blender connector installed ten minutes ago, whose
/// launch plan runs a script that notes the start and never connects.
struct Installed {
    app: Router,
    service: ImportService,
    gs: GatewayState,
    adapter: Adapter,
    redeemer: Arc<MockRedeemer>,
    /// How long ago the user opened Blender themselves.
    opened: Arc<Mutex<Option<Duration>>>,
    cdn: Cdn,
    dir: tempfile::TempDir,
    _staging: tempfile::TempDir,
}

impl Installed {
    async fn new() -> Self {
        use meshy_dcc_lifecycle::domain::start_instance::LAUNCH_PLAN_DIR_NAME;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let cdn = cdn().await;
        let blender = dir.path().join("blender");
        std::fs::write(
            &blender,
            format!(
                "#!/bin/sh\ncd '{}'\necho \"$MESHY_DCC_START_OPERATION_ID\" > id\nmv id started\n",
                dir.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&blender, std::fs::Permissions::from_mode(0o755)).unwrap();
        let plans = gs.registry.registry_dir().join(LAUNCH_PLAN_DIR_NAME);
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(
            plans.join("blender.json"),
            json!({"dcc_type": "blender", "executable": blender, "argv": ["{executable}"]})
                .to_string(),
        )
        .unwrap();

        let opened: Arc<Mutex<Option<Duration>>> = Arc::default();
        let age = opened.clone();
        // This process stands in for Blender, so its registry rows are live.
        let processes = HostProcesses::listed_by(move || {
            Some(
                age.lock()
                    .iter()
                    .map(|age| HostProcess {
                        pid: std::process::id(),
                        executable: blender.clone(),
                        command: vec![blender.display().to_string()],
                        started_at: SystemTime::now() - *age,
                    })
                    .collect(),
            )
        });
        let host = GatewayImportHost::new(gs.clone())
            .with_installed_hosts(Arc::new(|| {
                vec![InstalledDccInfo {
                    dcc_type: "blender".into(),
                    display_name: "Blender".into(),
                    can_auto_launch: true,
                    installed: true,
                    installed_at: Some(SystemTime::now() - Duration::from_secs(600)),
                    ..InstalledDccInfo::default()
                }]
            }))
            .with_processes(processes);
        let redeemer = MockRedeemer::signed_in();
        redeemer.answer(&ticket(1), MockAnswer::Url(cdn.url("/hero.glb")));
        let service = ImportService::new(Arc::new(host), fetcher(&cdn, staging.path()))
            .with_ticket_redeemer(redeemer.clone());
        Self {
            app: routes(&service),
            service,
            gs,
            adapter: importing_adapter(&["Hero"]).await,
            redeemer,
            opened,
            cdn,
            dir,
            _staging: staging,
        }
    }

    fn open(&self, age_secs: u64) {
        *self.opened.lock() = Some(Duration::from_secs(age_secs));
    }

    /// Blender's connector registers, with the ID of the start if an import
    /// started it.
    fn connect(&self) -> String {
        let declared = Some(declaration("blender", &["glb"], false, false));
        let id = register(&self.gs, "blender", self.adapter.port, declared, OLD);
        if let Ok(start) = std::fs::read_to_string(self.dir.path().join("started")) {
            let mut entry = self.gs.registry.list_all().remove(0);
            entry
                .metadata
                .insert("meshy_dcc_operation_id".into(), start.trim().into());
            self.gs.registry.register(entry).unwrap();
        }
        id
    }

    /// The connected instances cannot take calls yet.
    fn still_loading(&self) {
        for mut entry in self.gs.registry.list_all() {
            entry.status = ServiceStatus::Booting;
            entry.port = 0;
            entry.metadata.remove("mcp_url");
            self.gs.registry.register(entry).unwrap();
        }
    }

    /// Send a model, confirming the start; returns the job ID.
    async fn send(&self, source: Value) -> String {
        let mut body = json!({"dcc_type": "blender", "auto_launch_confirmed": true});
        body.as_object_mut()
            .unwrap()
            .extend(source.as_object().unwrap().clone());
        let (status, accepted) = post_import(&self.app, body).await;
        assert_eq!(status, 202, "{accepted}");
        accepted["job_id"].as_str().unwrap().to_string()
    }

    fn by_url(&self) -> Value {
        json!({"url": self.cdn.url("/hero.glb"), "format": "glb"})
    }

    async fn run_state(&self) -> HostRunState {
        self.service.targets().await.installed_dccs[0].run_state
    }

    fn started(&self) -> bool {
        self.dir.path().join("started").exists()
    }
}

/// Blender was open before its connector was installed: the import ends
/// without a second Blender. Once Blender has been restarted and connected,
/// the model goes there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_open_host_without_its_connector_is_not_started_again() {
    let l = Installed::new().await;
    l.open(3600);
    assert_eq!(l.run_state().await, HostRunState::RestartRequired);
    let job = settle(&l.app, &l.send(l.by_url()).await).await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "host_restart_required", "{job}");
    assert_eq!(job["stage"], "launching_host", "{job}");
    assert_eq!(job["retryable"], false, "{job}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!l.started(), "a second copy was started");

    l.open(5);
    let instance = l.connect();
    assert_eq!(
        l.run_state().await,
        HostRunState::NotRunning,
        "not looked up"
    );
    let job = settle(&l.app, &l.send(l.by_url()).await).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["instance_id"], instance.as_str());
    assert!(!l.started());
}

/// The user opens Blender while the import waits for a Meshy account, and it
/// is still loading when the account is there: the import waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_opened_during_the_account_wait_gets_the_import() {
    use meshy_dcc_cloud::token_store::SignIn;

    let l = Installed::new().await;
    l.redeemer.set_sign_in(SignIn::SignedOut);
    let job_id = l.send(json!({"ticket": ticket(1)})).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    l.open(5);
    l.redeemer
        .set_sign_in(SignIn::SignedIn { id: "new".into() });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(get_job(&l.app, &job_id).await.1["status"], "running");
    let instance = l.connect();
    let job = settle(&l.app, &job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["instance_id"], instance.as_str());
    assert!(!l.started(), "a second copy was started");
}

/// A host that takes more than a minute to load is not told to restart while
/// an import starts it, or once its connector has registered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_that_is_connecting_needs_no_restart() {
    let l = Installed::new().await;
    // An import starts Blender, which is slow to connect.
    let job_id = l.send(l.by_url()).await;
    while !l.started() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    l.open(70);
    assert_eq!(l.run_state().await, HostRunState::Starting);
    l.connect();
    assert_eq!(settle(&l.app, &job_id).await["status"], "ok");

    // It registered, but cannot take calls yet.
    l.still_loading();
    assert_eq!(l.run_state().await, HostRunState::Starting);
}

/// Two open copies that are both still loading: the import asks to be sent
/// again instead of going into either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_of_several_loading_hosts_is_never_picked() {
    let l = Installed::new().await;
    l.open(5);
    l.connect();
    l.connect();
    l.still_loading();
    let job = settle(&l.app, &l.send(l.by_url()).await).await;
    assert_eq!(job["code"], "ambiguous_instance", "{job}");
    assert_eq!(job["stage"], "launching_host", "{job}");
    assert!(l.adapter.import_calls().is_empty());
    assert!(!l.started());
}
