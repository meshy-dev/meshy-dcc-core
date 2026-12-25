//! A gateway that `list` or `health` started stays on the release it started
//! with: it leaves the server's staged update in place, and a gateway the CLI
//! runs keeps the old CLI image after the next command applies the CLI's
//! update. The commands after it find that gateway already running. So the
//! first command that acts restarts it when it is idle, and the restart brings
//! the update. A busy gateway is left alone and the command only says that an
//! update is waiting.
//!
//! A gateway that a release before the user registry started reads only the
//! previous registry, so a host registered in the user registry stays out of
//! its list. It is left running too; the command says that such hosts appear
//! once it restarts.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use meshy_dcc_lifecycle::application::local_instance::transition_snapshot;
use meshy_dcc_transport::discovery::file_registry::{
    FileRegistry, RegistrySnapshot, probe_sentinel_lock,
};
use meshy_dcc_transport::discovery::types::GATEWAY_SENTINEL_DCC_TYPE;
use serde_json::{Value, json};

use super::{EnsureGatewayArgs, GatewayExecutable, LaunchFlags, ensure};
use crate::application::gateway_ctrl::{
    gateway_sentinel_pid, gateway_sentinel_targets, recorded_launch_flags,
};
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

/// A running gateway that a status command started, and that a restart would
/// move to the release on disk.
pub(super) struct LeftBehind {
    pid: u32,
    /// The binary whose update the restart brings.
    binary: &'static str,
}

/// The gateway at `args`' endpoint when a status command started it and a
/// restart would bring an update. Reads files only, except that a gateway the
/// CLI runs is asked for its version.
pub(super) async fn left_behind_gateway(
    args: &EnsureGatewayArgs,
    replacement: Option<&GatewayExecutable>,
) -> Option<LeftBehind> {
    if !args.allow_staged_restart || meshy_dcc_updater::leave_staged::leaving() {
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
    update_waits.then_some(LeftBehind { pid, binary })
}

/// Restart `left_behind_gateway` when it is idle. Returns the on/off
/// options of the gateway it stopped, so the caller starts a new one with them,
/// and `None` when the gateway keeps running. Call it under the launch lock, so no other command
/// starts a gateway in between.
pub(super) async fn restart_left_behind_gateway(
    args: &EnsureGatewayArgs,
    replacement: Option<&GatewayExecutable>,
) -> anyhow::Result<Option<LaunchFlags>> {
    let Some(LeftBehind { pid, binary }) = left_behind_gateway(args, replacement).await else {
        return Ok(None);
    };
    if !gateway_idle(args).await {
        waiting(binary, "gateway_busy");
        return Ok(None);
    }
    eprintln!("info: restarting the idle gateway so the {binary} update applies");
    let flags = recorded_launch_flags(&args.registry_dir, pid);
    // For the next gateway, should this process be killed before it is up.
    ensure::restart_options::keep(&args.registry_dir, args.port, &flags);
    if let Err(error) = ensure::stop_process(pid) {
        ensure::restart_options::forget(&args.registry_dir, args.port);
        eprintln!("warning: could not stop the gateway (pid {pid}): {error:#}");
        waiting(binary, "gateway_stop_failed");
        return Ok(None);
    }
    let deadline = Instant::now() + STOP_TIMEOUT;
    while ensure::is_process_alive(pid) || ensure::gateway_health_ok(&args.host, args.port).await {
        // The gateway was asked to stop, so it is no longer one to use.
        anyhow::ensure!(
            Instant::now() < deadline,
            "the gateway (pid {pid}) did not stop within {}s of the restart that applies the \
             {binary} update; run `{RESTART_COMMAND}`",
            STOP_TIMEOUT.as_secs()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(Some(flags))
}

/// Note the gateway at `args`' endpoint when a release before the user
/// registry started it: its sentinel is only in the previous registry and does
/// not say that it reads the user registry too, so hosts registered in
/// `args.registry_dir` stay out of its list until it restarts. It keeps
/// running; restarting it is the user's call.
pub(super) fn note_previous_registry_gateway(
    args: &EnsureGatewayArgs,
    replacement: Option<&GatewayExecutable>,
) {
    let Some(previous) = previous_registry(&args.registry_dir) else {
        return;
    };
    let Some(pid) = previous_registry_gateway(args, &previous) else {
        return;
    };
    let command = registry_restart_command(args, &previous, pid, replacement);
    let (notice, message) = previous_registry_notice(pid, &previous, command.as_deref());
    if NOTICE.set(notice).is_ok() {
        eprintln!("info: {message}");
    }
}

// Reuse the discovery result. A read-only command must not launch a candidate
// to probe it, and a client-only executable cannot replace the gateway itself.
fn registry_restart_command(
    args: &EnsureGatewayArgs,
    previous: &Path,
    pid: u32,
    replacement: Option<&GatewayExecutable>,
) -> Option<String> {
    if cfg!(feature = "gateway") {
        return Some(RESTART_COMMAND.to_owned());
    }
    let replacement = replacement?;
    let server = &replacement.path;
    let cli = crate::application::current_exe::current_exe().ok()?;
    let metadata = server.metadata().ok()?;
    if !metadata.is_file() || *server == cli {
        return None;
    }
    // A renamed copy of this client cannot serve the gateway either.
    if metadata.len() == cli.metadata().ok()?.len()
        && meshy_dcc_updater::sha256_file(server).ok()?
            == meshy_dcc_updater::sha256_file(&cli).ok()?
    {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o111 == 0 {
            return None;
        }
    }
    // Only take settings from the matching live process. Older gateways
    // without a launch record use the configured auto-start settings.
    let launch = ensure::launch_manifest_path(previous, args.port);
    let settings = meshy_dcc_paths::read_transition_file(previous, &launch)
        .ok()
        .and_then(|data| serde_json::from_str::<Value>(&data).ok())
        .filter(|value| {
            value["pid"] == pid && value["host"] == args.host && value["port"] == args.port
        })
        .unwrap_or_default();
    let remote_host = settings["remote_host"]
        .as_str()
        .unwrap_or(&args.remote_host);
    let remote_port = settings["remote_port"]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(args.remote_port);
    let idle = settings["gateway_idle_timeout_secs"]
        .as_u64()
        .unwrap_or_else(|| args.idle_timeout_secs());
    // Keep the server link name so a versioned target retains its update slot.
    let discovered = std::path::absolute(&replacement.discovered_path).ok()?;
    // Use the actual client and endpoint even when the CLI has been renamed
    // or discovery used a one-off --auto-gateway-bin override. As with
    // auto-start, allow 90 seconds for the old listener's port to free up.
    #[cfg(not(windows))]
    use crate::application::service::shell_single_quote as quote;
    #[cfg(windows)]
    let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let invoke = if cfg!(windows) { "& " } else { "" };
    Some(format!(
        "{invoke}{} gateway restart --host {} --port {} --gateway-bin {} --remote-host {} --remote-port {remote_port} --gateway-idle-timeout-secs {idle} --wait-timeout-secs 90",
        quote(cli.to_str()?),
        quote(&args.host),
        args.port,
        quote(discovered.to_str()?),
        quote(remote_host),
    ))
}

/// The legacy temp-dir registry read alongside `registry_dir`, when it is
/// read (see [`meshy_dcc_paths::transition_registry_dir`]).
fn previous_registry(registry_dir: &Path) -> Option<PathBuf> {
    meshy_dcc_paths::transition_registry_dir(registry_dir)
        .filter(|dir| *dir == meshy_dcc_paths::legacy_registry_dir())
}

/// The pid of the gateway at `args`' endpoint when only the `previous`
/// registry holds its sentinel and the sentinel lacks the
/// `registry_transition_reads` marker that gateways reading both registries
/// set.
fn previous_registry_gateway(args: &EnsureGatewayArgs, previous: &Path) -> Option<u32> {
    let own = FileRegistry::read_snapshot(&args.registry_dir).ok()?;
    if !sentinel_pids(&own, args).is_empty() {
        return None;
    }
    let mut theirs = transition_snapshot(previous)?;
    theirs.live.retain(|entry| {
        entry
            .metadata
            .get("registry_transition_reads")
            .is_none_or(|value| value != "1")
    });
    match sentinel_pids(&theirs, args).as_slice() {
        [pid] => Some(*pid),
        _ => None,
    }
}

/// The `gateway_restart_pending` notice and the message for the gateway `pid`
/// of the `previous` registry.
fn previous_registry_notice(pid: u32, previous: &Path, command: Option<&str>) -> (Value, String) {
    let action = match command {
        Some(command) => format!("Run `{command}`."),
        None => "Restart the gateway through the desktop installation that started it or through its original installation channel.".to_owned(),
    };
    let message = format!(
        "the running gateway (pid {pid}) was started by an earlier release and reads only the \
         previous registry {}. Hosts started now appear in `meshy-dcc list` only after it \
         restarts. {action}",
        previous.display()
    );
    let mut notice = json!({
        "status": "pending_restart",
        "reason": "legacy_registry_gateway",
        "pid": pid,
        "previous_registry": previous,
        "message": message,
    });
    if let Some(command) = command {
        notice["restart_command"] = json!(command);
    }
    (notice, message)
}

fn waiting(binary: &str, reason: &str) {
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
}

/// `pid` holds the gateway sentinel for this endpoint. The sentinel's lock
/// goes with the process, so a PID the system has since given to another
/// program does not pass.
fn holds_gateway_sentinel(args: &EnsureGatewayArgs, pid: u32) -> bool {
    FileRegistry::read_snapshot(&args.registry_dir)
        .is_ok_and(|snapshot| sentinel_pids(&snapshot, args).contains(&pid))
}

/// Pids of the live gateway sentinels in `snapshot` for `args`' endpoint
/// whose lock is still held.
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

/// A restart of the gateway at `executable` runs this very CLI, and the
/// gateway reports another version.
fn cli_gateway_outdated(executable: &Path, running_version: &str) -> bool {
    running_version != env!("CARGO_PKG_VERSION")
        && meshy_dcc_updater::current_exe()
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
    if snapshot
        .live
        .iter()
        .any(|entry| entry.dcc_type != GATEWAY_SENTINEL_DCC_TYPE)
    {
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
    no_backends
        && activity["state"] == "idle"
        && activity["pending_admin_writes"].as_u64() == Some(0)
}

/// The version the gateway reports in its REST contract.
async fn gateway_version(host: &str, port: u16) -> Option<String> {
    let doc = get_json(host, port, "/v1/openapi.json").await?;
    doc["info"]["version"].as_str().map(str::to_owned)
}

async fn get_json(host: &str, port: u16, path: &str) -> Option<Value> {
    let client = meshy_dcc_gateway_ensure::local_client_builder()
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
                gateway_idle_timeout_secs: Some(0),
                gateway_bin: None,
                wait_timeout_secs: 0,
                allow_staged_restart: true,
                launch_flags: Default::default(),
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
        let (notice, message) = previous_registry_notice(
            42,
            Path::new("/tmp/meshy-dcc-registry"),
            Some(RESTART_COMMAND),
        );
        assert_eq!(notice["status"], "pending_restart");
        assert_eq!(notice["reason"], "legacy_registry_gateway");
        assert_eq!(notice["restart_command"], RESTART_COMMAND);
        assert_eq!(notice["pid"], 42);
        for part in ["meshy-dcc gateway restart", "meshy-dcc list", "pid 42"] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[cfg(not(feature = "gateway"))]
    #[test]
    fn client_only_restart_guidance_requires_a_launchable_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let server = dir.path().join(format!(
            "{GATEWAY_BINARY_NAME}{}",
            std::env::consts::EXE_SUFFIX
        ));
        let args = EnsureGatewayArgs {
            host: "127.0.0.1".into(),
            port: 19876,
            name: None,
            registry_dir: dir.path().into(),
            remote_host: "127.0.0.1".into(),
            remote_port: 0,
            gateway_idle_timeout_secs: Some(0),
            gateway_bin: None,
            wait_timeout_secs: 0,
            allow_staged_restart: true,
            launch_flags: Default::default(),
            pidfile: None,
        };
        let command = |path: Option<&Path>| {
            let replacement = path.map(|path| GatewayExecutable {
                discovered_path: path.to_owned(),
                path: path.to_owned(),
                update_binary: None,
            });
            registry_restart_command(&args, dir.path(), std::process::id(), replacement.as_ref())
        };
        assert!(command(None).is_none());
        assert!(command(Some(&server)).is_none());
        assert!(command(Some(dir.path())).is_none());
        let client = crate::application::current_exe::current_exe().unwrap();
        assert!(command(Some(&client)).is_none());
        std::fs::write(&server, b"server").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(command(Some(&server)).is_none());
            std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let restart = command(Some(&server)).unwrap();
        assert!(restart.contains("gateway restart"));
        assert!(restart.contains("--port 19876"));
        assert!(restart.contains("--gateway-bin"));
        assert!(restart.contains(server.file_name().unwrap().to_str().unwrap()));
        std::fs::copy(&client, &server).unwrap();
        assert!(command(Some(&server)).is_none());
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

    /// A gateway of this release started with the previous registry as its
    /// own also reads the user registry: its sentinel says so, and it is not
    /// taken for a gateway of an earlier release.
    #[cfg(unix)]
    #[test]
    fn a_gateway_that_reads_both_registries_is_not_noted() {
        let primary = tempfile::tempdir().unwrap();
        let legacy = tempfile::tempdir().unwrap();
        let port = 19_999;
        let pid = std::process::id();
        let args = EnsureGatewayArgs {
            host: "127.0.0.1".into(),
            port,
            name: None,
            registry_dir: primary.path().into(),
            remote_host: "127.0.0.1".into(),
            remote_port: 0,
            gateway_idle_timeout_secs: Some(0),
            gateway_bin: None,
            wait_timeout_secs: 0,
            allow_staged_restart: true,
            launch_flags: Default::default(),
            pidfile: None,
        };
        let registry = FileRegistry::new(legacy.path()).unwrap();
        let mut current = sentinel_row(port, pid);
        current
            .metadata
            .insert("registry_transition_reads".into(), "1".into());
        registry.register(current).unwrap();
        assert_eq!(previous_registry_gateway(&args, legacy.path()), None);

        // Without the marker it is a gateway of an earlier release.
        let older = tempfile::tempdir().unwrap();
        let older_registry = FileRegistry::new(older.path()).unwrap();
        older_registry.register(sentinel_row(port, pid)).unwrap();
        assert_eq!(previous_registry_gateway(&args, older.path()), Some(pid));
    }

    /// An idle or busy gateway of the previous registry keeps running when the
    /// CLI ensures the gateway; the command only notes it. Runs in a child
    /// process whose home and temp directory point into a sandbox, against a
    /// stand-in gateway that a grandchild process serves.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_previous_registry_gateway_is_noted_and_left_running() {
        const ROLE: &str = "MESHY_DCC_TEST_PREVIOUS_GATEWAY_ROLE";
        const PORT_FILE: &str = "MESHY_DCC_TEST_PREVIOUS_GATEWAY_PORT_FILE";
        const NAME: &str = "application::gateway_ensure::server_update::tests::a_previous_registry_gateway_is_noted_and_left_running";
        let child = |role: &str| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", NAME, "--nocapture"])
                .env(ROLE, role);
            command
        };
        match std::env::var(ROLE).as_deref() {
            Ok("gateway") => {
                use axum::{Json, Router, routing::get};
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let legacy =
                    FileRegistry::new(std::env::temp_dir().join("meshy-dcc-registry")).unwrap();
                legacy
                    .register(sentinel_row(port, std::process::id()))
                    .unwrap();
                // An earlier release reports no pending_admin_writes.
                let router = Router::new()
                    .route(
                        "/health",
                        get(|| async { Json(json!({"service": "meshy-dcc-gateway"})) }),
                    )
                    .route(
                        "/v1/instances",
                        get(|| async { Json(json!({"total": 0, "instances": []})) }),
                    )
                    .route(
                        "/v1/activity",
                        get(|| async { Json(json!({"state": "idle"})) }),
                    );
                std::fs::write(std::env::var(PORT_FILE).unwrap(), port.to_string()).unwrap();
                axum::serve(listener, router).await.unwrap();
                drop(legacy);
                return;
            }
            Ok("cli") => {
                let port_file = std::env::temp_dir().join("gateway.port");
                let mut gateway = child("gateway")
                    .env(PORT_FILE, &port_file)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(60);
                let port = loop {
                    if let Some(port) = std::fs::read_to_string(&port_file)
                        .ok()
                        .and_then(|raw| raw.parse::<u16>().ok())
                    {
                        break port;
                    }
                    assert!(Instant::now() < deadline, "stand-in gateway did not start");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                };
                let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
                let args = EnsureGatewayArgs {
                    host: "127.0.0.1".into(),
                    port,
                    name: None,
                    registry_dir: home.join(".meshy-dcc").join("registry"),
                    remote_host: "127.0.0.1".into(),
                    remote_port: 0,
                    gateway_idle_timeout_secs: Some(0),
                    // Nothing could replace the gateway.
                    gateway_bin: Some(std::env::temp_dir().join("missing-meshy-dcc-server")),
                    wait_timeout_secs: 1,
                    allow_staged_restart: true,
                    launch_flags: Default::default(),
                    pidfile: None,
                };
                let legacy =
                    FileRegistry::new(std::env::temp_dir().join("meshy-dcc-registry")).unwrap();
                for busy in [false, true] {
                    if busy {
                        legacy
                            .register(meshy_dcc_transport::discovery::types::ServiceEntry::new(
                                "blender",
                                "127.0.0.1",
                                1,
                            ))
                            .unwrap();
                    }
                    let ensured = super::super::ensure_gateway_running(&args).await;
                    let alive = gateway.try_wait().unwrap().is_none();
                    let ensured = ensured.unwrap_or_else(|error| {
                        panic!("busy={busy}: {error:#} (gateway alive: {alive})")
                    });
                    assert!(ensured.already_running, "busy={busy}");
                    assert!(alive, "busy={busy}: the gateway was stopped");
                    assert!(ensure::gateway_health_ok("127.0.0.1", port).await);
                }
                let notice = pending_server_update_notice().expect("a restart notice");
                assert_eq!(notice["reason"], "legacy_registry_gateway", "{notice}");
                if cfg!(feature = "gateway") {
                    assert_eq!(notice["restart_command"], RESTART_COMMAND, "{notice}");
                } else {
                    assert!(notice.get("restart_command").is_none(), "{notice}");
                    assert!(
                        notice["message"]
                            .as_str()
                            .unwrap()
                            .contains("desktop installation")
                    );
                }
                let _ = gateway.kill();
                let _ = gateway.wait();
                return;
            }
            _ => {}
        }

        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let temp = root.path().join("tmp");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&temp).unwrap();
        let output = child("cli")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("TMPDIR", &temp)
            .env("TMP", &temp)
            .env("TEMP", &temp)
            .env_remove("MESHY_DCC_REGISTRY_DIR")
            .env_remove("MESHY_DCC_DATA_DIR")
            .env_remove("MESHY_DCC_GATEWAY_BIN")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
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
