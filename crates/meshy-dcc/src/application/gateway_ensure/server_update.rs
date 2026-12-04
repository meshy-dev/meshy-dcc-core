//! A gateway that `list` or `health` started stays on the release it started
//! with: it leaves the server's staged update in place, and a gateway the CLI
//! runs keeps the old CLI image after the next command applies the CLI's
//! update. The commands after it find that gateway already running. So the
//! first command that acts restarts it when it is idle, and the restart brings
//! the update. A busy gateway is left alone and the command only says that an
//! update is waiting.

use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use meshy_dcc_transport::discovery::file_registry::{FileRegistry, probe_sentinel_lock};
use meshy_dcc_transport::discovery::types::GATEWAY_SENTINEL_DCC_TYPE;
use serde_json::{Value, json};

use super::{EnsureGatewayArgs, ensure};
use crate::application::gateway_ctrl::{gateway_sentinel_pid, gateway_sentinel_targets};
use crate::application::gateway_discovery::GATEWAY_BINARY_NAME;
use crate::application::update::CLI_BINARY_NAME;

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
    replacement: Option<&Path>,
) -> Option<LeftBehind> {
    if !args.allow_staged_restart || meshy_dcc_updater::leave_staged::leaving() {
        return None;
    }
    let replacement = replacement?;
    let manifest =
        std::fs::read(ensure::launch_manifest_path(&args.registry_dir, args.port)).ok()?;
    let manifest: Value = serde_json::from_slice(&manifest).ok()?;
    // The launch context is flattened into the manifest.
    if manifest["leaves_staged_update"] != json!(true) {
        return None;
    }
    let executable = Path::new(manifest["executable"].as_str()?);
    // A signed stage is bound to this executable's installation.
    if crate::application::current_exe::resolve(executable) != replacement {
        return None;
    }
    let pid = u32::try_from(manifest["pid"].as_u64()?).ok()?;
    if !holds_gateway_sentinel(args, pid) || crate::application::package_manager::detect().is_some()
    {
        return None;
    }
    let binary = match replacement.file_stem().and_then(|stem| stem.to_str())? {
        GATEWAY_BINARY_NAME => GATEWAY_BINARY_NAME,
        CLI_BINARY_NAME => CLI_BINARY_NAME,
        _ => return None,
    };
    let update_waits = if binary == GATEWAY_BINARY_NAME {
        meshy_dcc_updater::staged_update_pending(GATEWAY_BINARY_NAME, replacement)
    } else {
        // The CLI's update replaces the file this gateway runs from, so the
        // gateway lags behind once it reports a version other than ours.
        let running = gateway_version(&args.host, args.port).await?;
        cli_gateway_outdated(replacement, &running)
    };
    update_waits.then_some(LeftBehind { pid, binary })
}

/// Restart `left_behind_gateway` when it is idle. Returns `true` when it
/// stopped the gateway, so the caller starts a new one, and `false` when the
/// gateway keeps running. Call it under the launch lock, so no other command
/// starts a gateway in between.
pub(super) async fn restart_left_behind_gateway(
    args: &EnsureGatewayArgs,
    replacement: Option<&Path>,
) -> anyhow::Result<bool> {
    let Some(LeftBehind { pid, binary }) = left_behind_gateway(args, replacement).await else {
        return Ok(false);
    };
    if !gateway_idle(args).await {
        return Ok(waiting(binary, "gateway_busy"));
    }
    eprintln!("info: restarting the idle gateway so the {binary} update applies");
    if let Err(error) = ensure::stop_process(pid) {
        eprintln!("warning: could not stop the gateway (pid {pid}): {error:#}");
        return Ok(waiting(binary, "gateway_stop_failed"));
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
    Ok(true)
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
    FileRegistry::read_snapshot(&args.registry_dir).is_ok_and(|snapshot| {
        snapshot.live.iter().any(|entry| {
            entry.dcc_type == GATEWAY_SENTINEL_DCC_TYPE
                && gateway_sentinel_targets(entry, &args.host, args.port)
                && gateway_sentinel_pid(entry) == Some(pid)
                && entry
                    .sentinel_path
                    .as_deref()
                    .is_some_and(|path| probe_sentinel_lock(path).is_ok_and(|held| held))
        })
    })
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
