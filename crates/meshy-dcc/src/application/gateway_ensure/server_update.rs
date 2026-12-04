//! A gateway that `list` or `health` started stays on the release it started
//! with: it leaves the server's staged update in place, and a gateway the CLI
//! runs keeps the old CLI image after the next command applies the CLI's
//! update. The commands after it find that gateway already running. So the
//! first command that acts restarts it when it is idle, and the restart brings
//! the update. A busy gateway is left alone and the command only says that an
//! update is waiting.
//!
//! A gateway a release before the user registry started reads only the
//! previous registry, so it never sees a host registered in the user
//! registry. The same command restarts it when it is idle and otherwise says
//! that hosts started now stay out of the list until it restarts.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use meshy_dcc_lifecycle::application::local_instance::transition_snapshot;
use meshy_dcc_transport::discovery::file_registry::{
    FileRegistry, RegistrySnapshot, probe_sentinel_lock,
};
use meshy_dcc_transport::discovery::types::GATEWAY_SENTINEL_DCC_TYPE;
use serde_json::{Value, json};

use super::{EnsureGatewayArgs, GatewayExecutable, ensure};
use crate::application::gateway_ctrl::{gateway_sentinel_pid, gateway_sentinel_targets};
use crate::application::gateway_discovery::GATEWAY_BINARY_NAME;

const RESTART_COMMAND: &str = "meshy-dcc gateway restart";
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const STOP_TIMEOUT: Duration = Duration::from_secs(15);

static NOTICE: OnceLock<Value> = OnceLock::new();

/// The `gateway_restart_pending` entry for this command's output, set when an update
/// waits for a busy gateway.
pub fn pending_server_update_notice() -> Option<&'static Value> {
    NOTICE.get()
}

/// A running gateway that a restart would move to the release on disk.
pub(super) struct LeftBehind {
    pid: u32,
    reason: Reason,
}

enum Reason {
    /// A status command started it; the restart brings this binary's update.
    Update { binary: &'static str },
    /// A release before the user registry started it, and it reads only this
    /// previous registry.
    PreviousRegistry(PathBuf),
}

/// The gateway at `args`' endpoint when a restart would bring an update a
/// status command left, or when it reads only the previous registry. Reads
/// files only, except that a gateway the CLI runs is asked for its version.
pub(super) async fn left_behind_gateway(
    args: &EnsureGatewayArgs,
    replacement: Option<&GatewayExecutable>,
) -> Option<LeftBehind> {
    let previous = previous_registry(&args.registry_dir);
    left_behind_gateway_in(args, replacement, previous.as_deref()).await
}

/// The legacy temp-dir registry read alongside `registry_dir`, when it is
/// read (see [`meshy_dcc_paths::transition_registry_dir`]).
fn previous_registry(registry_dir: &Path) -> Option<PathBuf> {
    meshy_dcc_paths::transition_registry_dir(registry_dir)
        .filter(|dir| *dir == meshy_dcc_paths::legacy_registry_dir())
}

async fn left_behind_gateway_in(
    args: &EnsureGatewayArgs,
    replacement: Option<&GatewayExecutable>,
    previous: Option<&Path>,
) -> Option<LeftBehind> {
    if !args.allow_staged_restart {
        return None;
    }
    if let Some(found) = update_left_behind(args, replacement).await {
        return Some(found);
    }
    let previous = previous?;
    previous_registry_gateway(args, previous).map(|pid| LeftBehind {
        pid,
        reason: Reason::PreviousRegistry(previous.to_path_buf()),
    })
}

async fn update_left_behind(
    args: &EnsureGatewayArgs,
    replacement: Option<&GatewayExecutable>,
) -> Option<LeftBehind> {
    if meshy_dcc_updater::leave_staged::leaving() {
        return None;
    }
    let replacement = replacement?;
    let binary = replacement.update_binary?;
    let manifest =
        std::fs::read(ensure::launch_manifest_path(&args.registry_dir, args.port)).ok()?;
    let manifest: Value = serde_json::from_slice(&manifest).ok()?;
    // The launch context is flattened into the manifest.
    if manifest["leaves_staged_update"] != json!(true) {
        return None;
    }
    let executable = Path::new(manifest["executable"].as_str()?);
    // A signed stage is bound to this executable's installation.
    if crate::application::current_exe::resolve(executable) != replacement.path {
        return None;
    }
    let pid = u32::try_from(manifest["pid"].as_u64()?).ok()?;
    if !holds_gateway_sentinel(args, pid) || crate::application::package_manager::detect().is_some()
    {
        return None;
    }
    let update_waits = if binary == GATEWAY_BINARY_NAME {
        meshy_dcc_updater::staged_update_pending(GATEWAY_BINARY_NAME, &replacement.path)
    } else {
        // The CLI's update replaces the file this gateway runs from, so the
        // gateway lags behind once it reports a version other than ours.
        let running = gateway_version(&args.host, args.port).await?;
        cli_gateway_outdated(&replacement.path, &running)
    };
    update_waits.then_some(LeftBehind {
        pid,
        reason: Reason::Update { binary },
    })
}

/// The pid of the gateway at `args`' endpoint when only the `previous`
/// registry holds its sentinel: a release before the user registry started
/// it, and it reads only that registry.
fn previous_registry_gateway(args: &EnsureGatewayArgs, previous: &Path) -> Option<u32> {
    let own = FileRegistry::read_snapshot(&args.registry_dir).ok()?;
    if !sentinel_pids(&own, args).is_empty() {
        return None;
    }
    match sentinel_pids(&transition_snapshot(previous)?, args).as_slice() {
        [pid] => Some(*pid),
        _ => None,
    }
}

/// Pids of the live gateway sentinels in `snapshot` for `args`' endpoint
/// whose lock is still held: the lock goes with the process.
fn sentinel_pids(snapshot: &RegistrySnapshot, args: &EnsureGatewayArgs) -> Vec<u32> {
    let mut pids: Vec<u32> = snapshot
        .live
        .iter()
        .filter(|entry| {
            entry.dcc_type == GATEWAY_SENTINEL_DCC_TYPE
                && gateway_sentinel_targets(entry, &args.host, args.port)
                && entry
                    .sentinel_path
                    .as_deref()
                    .is_some_and(|path| probe_sentinel_lock(path).is_ok_and(|held| held))
        })
        .filter_map(gateway_sentinel_pid)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// Restart `left_behind_gateway` when it is idle. Returns `true` when it
/// stopped the gateway, so the caller starts a new one, and `false` when the
/// gateway keeps running. Call it under the launch lock, so no other command
/// starts a gateway in between.
pub(super) async fn restart_left_behind_gateway(
    args: &EnsureGatewayArgs,
    replacement: Option<&GatewayExecutable>,
) -> anyhow::Result<bool> {
    let previous = previous_registry(&args.registry_dir);
    restart_left_behind_gateway_in(
        args,
        replacement,
        previous.as_deref(),
        ensure::listener_pids_on_port,
    )
    .await
}

async fn restart_left_behind_gateway_in(
    args: &EnsureGatewayArgs,
    replacement: Option<&GatewayExecutable>,
    previous: Option<&Path>,
    listeners: impl Fn(u16) -> Vec<u32>,
) -> anyhow::Result<bool> {
    let Some(LeftBehind { pid, reason }) =
        left_behind_gateway_in(args, replacement, previous).await
    else {
        return Ok(false);
    };
    let why = match &reason {
        Reason::Update { binary } => {
            if !gateway_idle(args).await {
                return Ok(waiting(binary, "gateway_busy"));
            }
            format!("so the {binary} update applies")
        }
        Reason::PreviousRegistry(previous) => {
            // A pid that does not hold the endpoint may belong to an
            // unrelated process by now.
            if !listeners(args.port).contains(&pid) {
                return Ok(previous_registry_waiting(
                    "pid_not_listening",
                    pid,
                    previous,
                ));
            }
            if !previous_registry_gateway_idle(args, previous).await {
                return Ok(previous_registry_waiting("gateway_busy", pid, previous));
            }
            "that an earlier release started, so it reads this registry".to_string()
        }
    };
    eprintln!("info: restarting the idle gateway (pid {pid}) {why}");
    if let Err(error) = ensure::stop_process(pid) {
        eprintln!("warning: could not stop the gateway (pid {pid}): {error:#}");
        return Ok(match &reason {
            Reason::Update { binary } => waiting(binary, "gateway_stop_failed"),
            Reason::PreviousRegistry(previous) => {
                previous_registry_waiting("gateway_stop_failed", pid, previous)
            }
        });
    }
    let deadline = Instant::now() + STOP_TIMEOUT;
    while ensure::is_process_alive(pid) || ensure::gateway_health_ok(&args.host, args.port).await {
        // The gateway was asked to stop, so it is no longer one to use.
        anyhow::ensure!(
            Instant::now() < deadline,
            "the gateway (pid {pid}) did not stop within {}s of the restart {why}; run \
             `{RESTART_COMMAND}`",
            STOP_TIMEOUT.as_secs()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(true)
}

/// The `gateway_restart_pending` notice and the message for a gateway of the
/// `previous` registry that keeps running because of `blocked_by`.
fn previous_registry_notice(blocked_by: &str, pid: u32, previous: &Path) -> (Value, String) {
    let message = format!(
        "the running gateway (pid {pid}) was started by an earlier release and reads only the \
         previous registry {}. Hosts started now appear in `meshy-dcc list` only after it \
         restarts; run `{RESTART_COMMAND}`",
        previous.display()
    );
    let notice = json!({
        "status": "pending_restart",
        "reason": "gateway_reads_previous_registry",
        "restart_blocked_by": blocked_by,
        "pid": pid,
        "previous_registry": previous,
        "restart_command": RESTART_COMMAND,
        "message": message,
    });
    (notice, message)
}

fn previous_registry_waiting(blocked_by: &str, pid: u32, previous: &Path) -> bool {
    let (notice, message) = previous_registry_notice(blocked_by, pid, previous);
    if NOTICE.set(notice).is_ok() {
        eprintln!("info: {message}");
    }
    false
}

fn waiting(binary: &str, reason: &str) -> bool {
    if NOTICE
        .set(json!({
            "status": "pending_restart",
            "reason": reason,
            "binary": binary,
            "restart_command": RESTART_COMMAND,
        }))
        .is_ok()
    {
        eprintln!("info: a {binary} update is waiting; it takes effect after `{RESTART_COMMAND}`");
    }
    false
}

/// `pid` holds the gateway sentinel for this endpoint. The sentinel's lock
/// goes with the process, so a PID the system has since given to another
/// program does not pass.
fn holds_gateway_sentinel(args: &EnsureGatewayArgs, pid: u32) -> bool {
    FileRegistry::read_snapshot(&args.registry_dir)
        .is_ok_and(|snapshot| sentinel_pids(&snapshot, args).contains(&pid))
}

/// A restart of the gateway at `executable` runs this very CLI, and the
/// gateway reports another version.
fn cli_gateway_outdated(executable: &Path, running_version: &str) -> bool {
    running_version != env!("CARGO_PKG_VERSION")
        && std::env::current_exe()
            .and_then(|current| Ok(current.canonicalize()? == executable.canonicalize()?))
            .unwrap_or(false)
}

/// Idle: no DCC host in the registry (one that is booting or not answering
/// counts) or registered over HTTP, and no call, job, lifecycle operation,
/// or admin write running. Anything that cannot be read counts as busy.
///
/// An open `meshy-dcc ui` page does not count. The page reconnects after a
/// restart, as it does after its own update button restarts the gateway, and
/// the gateway cannot tell the page's polls from those of the CLI and the host
/// guardians, which read the same health endpoint.
async fn gateway_idle(args: &EnsureGatewayArgs) -> bool {
    let Ok(snapshot) = FileRegistry::read_snapshot(&args.registry_dir) else {
        return false;
    };
    probes_idle(args, &[snapshot], false).await
}

/// [`gateway_idle`] for a gateway of the `previous` registry: no DCC host in
/// that registry either, and `pending_admin_writes` may be missing, as no
/// release before the user registry reports it.
async fn previous_registry_gateway_idle(args: &EnsureGatewayArgs, previous: &Path) -> bool {
    let (Ok(own), Some(theirs)) = (
        FileRegistry::read_snapshot(&args.registry_dir),
        transition_snapshot(previous),
    ) else {
        return false;
    };
    probes_idle(args, &[own, theirs], true).await
}

async fn probes_idle(
    args: &EnsureGatewayArgs,
    snapshots: &[RegistrySnapshot],
    admin_writes_unreported: bool,
) -> bool {
    if snapshots.iter().any(|snapshot| {
        snapshot
            .live
            .iter()
            .any(|entry| entry.dcc_type != GATEWAY_SENTINEL_DCC_TYPE)
    }) {
        return false;
    }
    let Some(instances) = get_json(&args.host, args.port, "/v1/instances").await else {
        return false;
    };
    let Some(activity) = get_json(&args.host, args.port, "/v1/activity").await else {
        return false;
    };
    let no_backends = instances["total"].as_u64() == Some(0)
        && instances["instances"]
            .as_array()
            .is_some_and(|rows| rows.is_empty());
    // An older gateway may report idle while it handles an admin write.
    let admin_writes = &activity["pending_admin_writes"];
    no_backends
        && activity["state"] == "idle"
        && (admin_writes.as_u64() == Some(0) || (admin_writes.is_null() && admin_writes_unreported))
}

/// The version the gateway reports in its REST contract.
async fn gateway_version(host: &str, port: u16) -> Option<String> {
    let doc = get_json(host, port, "/v1/openapi.json").await?;
    doc["info"]["version"].as_str().map(str::to_owned)
}

async fn get_json(host: &str, port: u16, path: &str) -> Option<Value> {
    let client = reqwest::Client::builder()
        .timeout(PROBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let response = client
        .get(format!("http://{host}:{port}{path}"))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    response.json().await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gateway_idleness_requires_an_empty_registry_and_both_readable_probes() {
        use axum::{Json, Router, http::StatusCode, routing::get};
        use meshy_dcc_transport::discovery::types::ServiceEntry;

        let empty = json!({"total":0,"instances":[]});
        let idle_activity = json!({"state":"idle","pending_admin_writes":0});
        for (registry_backend, instances, activity, idle) in [
            (
                false,
                Some(empty.clone()),
                Some(idle_activity.clone()),
                true,
            ),
            (
                true,
                Some(empty.clone()),
                Some(idle_activity.clone()),
                false,
            ),
            (
                false,
                Some(empty.clone()),
                Some(json!({"state":"busy","pending_admin_writes":0})),
                false,
            ),
            (
                false,
                Some(empty.clone()),
                Some(json!({"state":"unknown","pending_admin_writes":0})),
                false,
            ),
            (
                false,
                Some(empty.clone()),
                Some(json!({"state":"idle"})),
                false,
            ),
            (
                false,
                Some(empty.clone()),
                Some(json!({"state":"idle","pending_admin_writes":1})),
                false,
            ),
            (false, Some(empty), None, false),
            (false, None, Some(idle_activity), false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let registry = FileRegistry::new(dir.path()).unwrap();
            if registry_backend {
                registry
                    .register(ServiceEntry::new("fixture", "127.0.0.1", 1))
                    .unwrap();
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let args = EnsureGatewayArgs {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
                name: None,
                registry_dir: dir.path().into(),
                remote_host: "127.0.0.1".into(),
                remote_port: 0,
                gateway_idle_timeout_secs: 0,
                gateway_bin: None,
                wait_timeout_secs: 0,
                allow_staged_restart: true,
                pidfile: None,
            };
            let activity_details = format!("{activity:?}");
            let router = Router::new()
                .route(
                    "/v1/instances",
                    get(move || async move {
                        instances.map(Json).ok_or(StatusCode::SERVICE_UNAVAILABLE)
                    }),
                )
                .route(
                    "/v1/activity",
                    get(move || async move {
                        activity.map(Json).ok_or(StatusCode::SERVICE_UNAVAILABLE)
                    }),
                );
            let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let observed = gateway_idle(&args).await;
            task.abort();
            assert_eq!(
                observed, idle,
                "registry_backend={registry_backend}, activity={activity_details}"
            );
        }
    }

    #[test]
    fn the_previous_registry_notice_names_the_reason_and_the_restart() {
        let (notice, message) =
            previous_registry_notice("gateway_busy", 42, Path::new("/tmp/meshy-dcc-registry"));
        assert_eq!(notice["status"], "pending_restart");
        assert_eq!(notice["reason"], "gateway_reads_previous_registry");
        assert_eq!(notice["restart_blocked_by"], "gateway_busy");
        assert_eq!(notice["restart_command"], RESTART_COMMAND);
        assert_eq!(notice["pid"], 42);
        for part in ["meshy-dcc gateway restart", "meshy-dcc list", "pid 42"] {
            assert!(message.contains(part), "{message}");
        }
    }

    /// A gateway an earlier release started: a stand-in process whose
    /// sentinel is only in the previous registry, behind an endpoint that
    /// answers like that release (no `pending_admin_writes`) and goes away
    /// with the process.
    #[cfg(unix)]
    struct PreviousGateway {
        args: EnsureGatewayArgs,
        primary: tempfile::TempDir,
        legacy: tempfile::TempDir,
        registry: FileRegistry,
        child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
        pid: u32,
        server: tokio::task::JoinHandle<()>,
    }

    #[cfg(unix)]
    impl PreviousGateway {
        async fn start(activity: Value) -> Self {
            use axum::{Json, Router, routing::get};
            use std::future::IntoFuture;

            let child = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap();
            let pid = child.id();
            let child = std::sync::Arc::new(std::sync::Mutex::new(child));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let router = Router::new()
                .route("/health", get(|| async { "ok" }))
                .route(
                    "/v1/instances",
                    get(|| async { Json(json!({"total": 0, "instances": []})) }),
                )
                .route(
                    "/v1/activity",
                    get(move || {
                        let activity = activity.clone();
                        async move { Json(activity) }
                    }),
                );
            let watched = child.clone();
            let server = tokio::spawn(async move {
                let exited = async move {
                    while watched.lock().unwrap().try_wait().unwrap().is_none() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                };
                tokio::select! {
                    _ = axum::serve(listener, router).into_future() => {}
                    () = exited => {}
                }
            });

            let primary = tempfile::tempdir().unwrap();
            let legacy = tempfile::tempdir().unwrap();
            let registry = FileRegistry::new(legacy.path()).unwrap();
            registry.register(sentinel_row(port, pid)).unwrap();
            let args = EnsureGatewayArgs {
                host: "127.0.0.1".into(),
                port,
                name: None,
                registry_dir: primary.path().into(),
                remote_host: "127.0.0.1".into(),
                remote_port: 0,
                gateway_idle_timeout_secs: 0,
                gateway_bin: None,
                wait_timeout_secs: 0,
                allow_staged_restart: true,
                pidfile: None,
            };
            Self {
                args,
                primary,
                legacy,
                registry,
                child,
                pid,
                server,
            }
        }

        async fn restart(&self, listeners: Vec<u32>) -> bool {
            restart_left_behind_gateway_in(&self.args, None, Some(self.legacy.path()), |port| {
                assert_eq!(port, self.args.port);
                listeners.clone()
            })
            .await
            .unwrap()
        }

        fn exited(&self) -> bool {
            self.child.lock().unwrap().try_wait().unwrap().is_some()
        }
    }

    #[cfg(unix)]
    impl Drop for PreviousGateway {
        fn drop(&mut self) {
            let mut child = self.child.lock().unwrap();
            let _ = child.kill();
            let _ = child.wait();
            self.server.abort();
        }
    }

    #[cfg(unix)]
    fn sentinel_row(port: u16, pid: u32) -> meshy_dcc_transport::discovery::types::ServiceEntry {
        let mut sentinel = meshy_dcc_transport::discovery::types::ServiceEntry::new(
            GATEWAY_SENTINEL_DCC_TYPE,
            "127.0.0.1",
            port,
        );
        sentinel.metadata.insert(
            "gateway_health_url".into(),
            format!("http://127.0.0.1:{port}/health"),
        );
        sentinel
            .metadata
            .insert("gateway_process_pid".into(), pid.to_string());
        sentinel
    }

    /// A gateway of the previous registry is restarted when it is idle
    /// without `pending_admin_writes`, which no earlier release reports, and
    /// its pid listens on the endpoint. Hosts in either registry, a busy
    /// gateway, a pid that does not listen there, or a sentinel in this
    /// registry too (the rules for a current gateway apply then) keep it
    /// running.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_previous_registry_gateway_restarts_only_when_idle_and_listening() {
        use meshy_dcc_transport::discovery::types::ServiceEntry;

        let gateway = PreviousGateway::start(json!({"state": "idle"})).await;
        gateway
            .registry
            .register(ServiceEntry::new("blender", "127.0.0.1", 1))
            .unwrap();
        assert!(!gateway.restart(vec![gateway.pid]).await, "host row there");
        assert!(!gateway.exited());

        let gateway = PreviousGateway::start(json!({"state": "idle"})).await;
        let primary = FileRegistry::new(gateway.primary.path()).unwrap();
        primary
            .register(ServiceEntry::new("blender", "127.0.0.1", 1))
            .unwrap();
        assert!(!gateway.restart(vec![gateway.pid]).await, "host row here");
        assert!(!gateway.exited());

        let gateway = PreviousGateway::start(json!({"state": "busy"})).await;
        assert!(!gateway.restart(vec![gateway.pid]).await, "busy");
        assert!(!gateway.exited());

        for listeners in [Vec::new(), vec![1]] {
            let gateway = PreviousGateway::start(json!({"state": "idle"})).await;
            assert!(!gateway.restart(listeners.clone()).await, "{listeners:?}");
            assert!(!gateway.exited());
        }

        let gateway = PreviousGateway::start(json!({"state": "idle"})).await;
        let primary = FileRegistry::new(gateway.primary.path()).unwrap();
        primary
            .register(sentinel_row(gateway.args.port, gateway.pid))
            .unwrap();
        assert!(
            !gateway.restart(vec![gateway.pid]).await,
            "sentinel here too"
        );
        assert!(!gateway.exited());

        let gateway = PreviousGateway::start(json!({"state": "idle"})).await;
        assert!(
            gateway.restart(vec![gateway.pid]).await,
            "idle and listening"
        );
        assert!(gateway.exited());
    }

    #[test]
    fn a_cli_gateway_is_outdated_only_when_a_restart_runs_a_different_version() {
        let current = std::env::current_exe().unwrap();
        assert!(cli_gateway_outdated(&current, "0.0.0-older"));
        assert!(cli_gateway_outdated(&current, "9999.0.0-newer"));
        assert!(!cli_gateway_outdated(&current, env!("CARGO_PKG_VERSION")));

        // A restart of a gateway that runs from another file would not run
        // this CLI, so its version says nothing about the update.
        let other = tempfile::NamedTempFile::new().unwrap();
        assert!(!cli_gateway_outdated(other.path(), "0.0.0-older"));
        assert!(!cli_gateway_outdated(
            Path::new("/nonexistent/meshy-dcc"),
            "0.0.0-older"
        ));
    }
}
