//! What the website is told about an installed DCC that is already open.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::http::Method;
use serde_json::{Value, json};

use meshy_dcc_gateway::import::testing::{gateway_state, send, ticket};
use meshy_dcc_gateway::import::{
    AssetFetcher, GatewayImportHost, HostProcess, HostProcesses, ImportService, InstalledDccInfo,
};
use meshy_dcc_transport::discovery::types::ServiceEntry;

use super::WebappBridge;
use super::tests::{loopback_router, settled};

const INSTALLED: Duration = Duration::from_secs(600);

/// `/webapp/v1` on a computer with one connector installed ten minutes ago.
struct Site {
    app: Router,
    listings: Arc<AtomicUsize>,
    dir: tempfile::TempDir,
}

/// The DCC that is installed, and how it is started.
struct Dcc {
    dcc_type: &'static str,
    args: &'static [&'static str],
    per_project: bool,
}

const BLENDER: Dcc = Dcc {
    dcc_type: "blender",
    args: &[],
    per_project: false,
};

impl Site {
    /// `running` is what runs, given the folder of the installed DCC;
    /// `connected` says the DCC has a live instance.
    fn new(
        dcc: &Dcc,
        connected: bool,
        running: impl Fn(&Path) -> Option<Vec<HostProcess>>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let gs = gateway_state(&dir.path().join("registry"));
        let executable = dir.path().join("app/host");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, b"#!/bin/sh\ntouch \"$0.started\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let plans = dir.path().join("registry/launch-plans");
        std::fs::create_dir_all(&plans).unwrap();
        let mut argv = vec!["{executable}"];
        argv.extend(dcc.args);
        std::fs::write(
            plans.join(format!("{}.json", dcc.dcc_type)),
            json!({"dcc_type": dcc.dcc_type, "executable": executable, "argv": argv}).to_string(),
        )
        .unwrap();
        if connected {
            let mut entry = ServiceEntry::new(dcc.dcc_type, "127.0.0.1", 9);
            entry.registered_at = SystemTime::now() - Duration::from_secs(120);
            entry.extras.insert(
                "capabilities".into(),
                json!({"scene_import": {
                    "version": 1, "skill": "s", "tool": "t", "formats": ["glb"]
                }}),
            );
            gs.registry.register(entry).unwrap();
        }
        let installed = InstalledDccInfo {
            dcc_type: dcc.dcc_type.into(),
            display_name: dcc.dcc_type.into(),
            per_project: dcc.per_project,
            can_auto_launch: !dcc.per_project,
            installed: true,
            installed_at: Some(SystemTime::now() - INSTALLED),
            ..InstalledDccInfo::default()
        };
        let listings = Arc::new(AtomicUsize::new(0));
        let (counted, running) = (listings.clone(), running(&dir.path().join("app")));
        let host = GatewayImportHost::new(gs.clone())
            .with_installed_hosts(Arc::new(move || vec![installed.clone()]))
            .with_processes(HostProcesses::listed_by(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                running.clone()
            }));
        let fetcher = AssetFetcher::for_loopback_test(
            vec!["127.0.0.1".to_string()],
            Some(vec![9]),
            dir.path().join("staging"),
            1024,
            1024,
        );
        let service = ImportService::new(Arc::new(host), fetcher);
        let app = loopback_router(&gs, WebappBridge::new(true).with_import_service(service));
        Self { app, listings, dir }
    }

    /// The `action`, `reason` and `command` of the installed DCC.
    async fn status(&self, dcc_type: &str) -> Value {
        let (status, body) = send(&self.app, Method::GET, "/webapp/v1/status", None).await;
        assert_eq!(status, 200, "{body}");
        let dccs = body["dccs"].as_array().unwrap();
        let dcc = dccs.iter().find(|dcc| dcc["dcc_type"] == dcc_type).unwrap();
        json!([dcc["action"], dcc["reason"], dcc["command"]])
    }

    fn started(&self) -> bool {
        self.dir.path().join("app/host.started").exists()
    }
}

/// A process that runs `executable` with `args`, opened `age` ago.
fn process(executable: PathBuf, args: &[&str], age: Duration) -> HostProcess {
    let mut command = vec![executable.display().to_string()];
    command.extend(args.iter().map(|arg| (*arg).to_string()));
    HostProcess {
        pid: std::process::id(),
        executable,
        command,
        started_at: SystemTime::now() - age,
    }
}

/// The installed DCC itself, opened `secs` ago.
fn opened(secs: u64) -> impl Fn(&Path) -> Option<Vec<HostProcess>> {
    move |app| {
        let age = Duration::from_secs(secs);
        Some(vec![process(app.join("host"), &[], age)])
    }
}

/// Open since before the install, or for a minute without connecting: the
/// user has to restart it. A status is asked for every few seconds, so the
/// processes are listed once for several.
#[tokio::test]
async fn a_dcc_that_is_open_without_its_connector_has_to_be_restarted() {
    for secs in [3600, 70] {
        let site = Site::new(&BLENDER, false, opened(secs));
        for _ in 0..3 {
            assert_eq!(
                site.status("blender").await,
                json!(["open", "host_restart_required", null])
            );
        }
        assert_eq!(site.listings.load(Ordering::SeqCst), 1);
    }
}

/// Opened after the install, less than a minute ago: it may still connect.
#[tokio::test]
async fn a_dcc_that_is_loading_is_only_waited_for() {
    let site = Site::new(&BLENDER, false, opened(20));
    assert_eq!(
        site.status("blender").await,
        json!(["open", "host_not_running", null])
    );
}

/// Nothing that runs is the installed DCC with a window, or it cannot be
/// told: it can be started as before.
#[tokio::test]
async fn a_dcc_that_is_not_open_can_be_started() {
    let hour = Duration::from_secs(3600);
    let launch = json!(["launch", "host_not_running", null]);
    let site = Site::new(&BLENDER, false, |_| Some(Vec::new()));
    assert_eq!(site.status("blender").await, launch, "nothing runs");
    let site = Site::new(&BLENDER, false, |_| None);
    assert_eq!(site.status("blender").await, launch, "unknown");
    let site = Site::new(&BLENDER, false, |app| {
        std::fs::create_dir_all(app.join("5.0")).unwrap();
        std::fs::write(app.join("5.0/host"), b"").unwrap();
        Some(vec![process(app.join("5.0/host"), &[], hour)])
    });
    assert_eq!(site.status("blender").await, launch, "another version");
    let site = Site::new(&BLENDER, false, |app| {
        Some(vec![process(app.join("host"), &["-b", "a.blend"], hour)])
    });
    assert_eq!(site.status("blender").await, launch, "a render");
}

/// A DCC that connects only when Meshy DCC starts it, one that is installed
/// into a project, and one that is connected answer as before, and nothing
/// is listed for them.
#[tokio::test]
async fn other_dccs_answer_as_before() {
    let zbrush = Dcc {
        dcc_type: "zbrush",
        args: &["-script", "/bridge.py"],
        ..BLENDER
    };
    let roblox = Dcc {
        dcc_type: "roblox",
        args: &["-I", "-m", "connector", "launch"],
        ..BLENDER
    };
    let unity = Dcc {
        dcc_type: "unity",
        per_project: true,
        ..BLENDER
    };
    for (dcc, connected, expected) in [
        (&zbrush, false, json!(["launch", "host_not_running", null])),
        (&roblox, false, json!(["launch", "host_not_running", null])),
        (
            &unity,
            false,
            json!(["open", "project_host_not_running", null]),
        ),
        (&BLENDER, true, json!(["import", null, null])),
    ] {
        let site = Site::new(dcc, connected, opened(3600));
        assert_eq!(site.status(dcc.dcc_type).await, expected);
        assert_eq!(site.listings.load(Ordering::SeqCst), 0, "{}", dcc.dcc_type);
    }
}

/// A confirmed import into a DCC that is open without its connector starts
/// nothing, and the website may use its older plugin.
#[tokio::test]
async fn a_confirmed_import_does_not_start_an_open_dcc_again() {
    let site = Site::new(&BLENDER, false, opened(3600));
    let request = json!({
        "request_id": "7b1e6a40-3c1f-4c8e-a0e3-2a9d1f2b7c55",
        "dcc_type": "blender",
        "ticket": ticket(1),
        "auto_launch_confirmed": true
    });
    let (status, accepted) =
        send(&site.app, Method::POST, "/webapp/v1/import", Some(&request)).await;
    assert_eq!(status, 202, "{accepted}");
    let job = settled(&site.app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "host_restart_required", "{job}");
    assert_eq!(job["stage"], "launching_host", "{job}");
    assert_eq!(job["retryable"], false, "{job}");
    assert_eq!(job["legacy_fallback"], true, "{job}");
    assert_eq!(
        job["details"]["raw_error"], "launch:restart_required",
        "{job}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!site.started(), "a second copy was started");
}
