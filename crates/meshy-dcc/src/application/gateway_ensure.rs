//! Gateway health check and auto-launch helpers.
//!
//! Ported from `meshy-dcc-sidecar`'s `gateway_daemon::launcher` and simplified:
//! - No version takeover (CLI is not a DCC adapter).
//! - No FileRegistry dependency.
//! - No adapter_version / adapter_dcc fields.
//!
//! Shared primitives (health check, launch lock, spawn, pidfile, process
//! utilities) live in `meshy-dcc-gateway-ensure`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Context;
use meshy_dcc_gateway_ensure as ensure;
use meshy_dcc_gateway_ensure::launch_flags::LaunchFlags;
use meshy_dcc_gateway_ensure::port_use::{PortState, PortUse, inspect_port};
use meshy_dcc_gateway_ensure::registered_service::{
    default_idle_timeout, only_telemetry_keeps_service_out, start_registered_service,
};
use serde::Serialize;

use super::gateway_discovery;
use crate::domain::refusal::{Refusal, RefusalKind};

mod server_update;
pub use server_update::pending_server_update_notice;

/// Outcome of an `ensure_gateway_running` call.
#[derive(Debug, Clone, Serialize)]
pub struct EnsureResult {
    pub host: String,
    pub port: u16,
    pub already_running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub registry_dir: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pidfile: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_binary: Option<PathBuf>,
    pub cli_version: String,
}

/// Parameters for `ensure_gateway_running`.
#[derive(Debug, Clone)]
pub struct EnsureGatewayArgs {
    pub host: String,
    pub port: u16,
    pub name: Option<String>,
    pub registry_dir: PathBuf,
    pub remote_host: String,
    pub remote_port: u16,
    /// `None`, when nobody chose one, is settled when a gateway is launched.
    pub gateway_idle_timeout_secs: Option<u64>,
    pub gateway_bin: Option<PathBuf>,
    pub wait_timeout_secs: u64,
    pub allow_staged_restart: bool,
    /// On/off options the gateway being replaced was started with.
    pub launch_flags: LaunchFlags,
    /// Optional path for the PID file written after a successful start.
    pub pidfile: Option<PathBuf>,
}

const TELEMETRY_HINT: &str = "info: Meshy DCC runs without the background service, so it does not \
     come back after a crash: telemetry is turned off in this terminal only. To turn it off for \
     good and keep the service, run `meshy-dcc telemetry off`, then `meshy-dcc gateway restart`.";

impl EnsureGatewayArgs {
    fn idle_timeout_secs(&self) -> u64 {
        self.gateway_idle_timeout_secs.unwrap_or_else(|| {
            default_idle_timeout(
                &self.host,
                self.port,
                ensure::idle_timeout::CLI_AUTO_ENSURE_DEFAULT,
            )
        })
    }
}

/// Ensure the gateway is reachable at `host:port`, launching it once if needed.
pub async fn ensure_gateway_running(args: &EnsureGatewayArgs) -> anyhow::Result<EnsureResult> {
    ensure_gateway_running_with_lock(args, None).await
}

/// As [`ensure_gateway_running`], for a restart that holds the launch lock of
/// `args.registry_dir` already.
pub(crate) async fn ensure_gateway_running_with_lock(
    args: &EnsureGatewayArgs,
    held: Option<ensure::LaunchLock>,
) -> anyhow::Result<EnsureResult> {
    if args.port == 0 {
        anyhow::bail!("gateway port must be non-zero");
    }

    let replacement = resolve_gateway_bin(args).await;
    let replacement_executable = replacement.as_ref().ok();
    // A gateway a status command left on its old release is restarted under
    // the launch lock below when idle; the launch then brings the update.
    if ensure::gateway_health_ok(&args.host, args.port).await
        && server_update::left_behind_gateway(args, replacement_executable)
            .await
            .is_none()
    {
        server_update::note_previous_registry_gateway(args, replacement_executable);
        return Ok(ensure_result(
            args,
            true,
            ensure::read_pid_from_pidfile(args.pidfile.as_deref()),
            args.gateway_bin.clone(),
        ));
    }

    std::fs::create_dir_all(&args.registry_dir)
        .with_context(|| format!("creating registry dir {}", args.registry_dir.display()))?;
    let lock_path = args.registry_dir.join("gateway-launch.lock");
    let started = Instant::now();
    match held.map_or_else(|| ensure::acquire_launch_lock(&lock_path), Ok) {
        Ok(_lock) => {
            let mut launch_flags = args.launch_flags.clone();
            // Double-check after acquiring the lock (race protection).
            if ensure::gateway_health_ok(&args.host, args.port).await {
                let Some(running) =
                    server_update::restart_left_behind_gateway(args, replacement_executable)
                        .await?
                else {
                    server_update::note_previous_registry_gateway(args, replacement_executable);
                    return Ok(ensure_result(
                        args,
                        true,
                        ensure::read_pid_from_pidfile(args.pidfile.as_deref()),
                        args.gateway_bin.clone(),
                    ));
                };
                launch_flags = launch_flags.or(running);
            }

            let exe = replacement?;
            if let Some(refusal) = port_taken(&args.host, args.port).await {
                return Err(refusal);
            }
            // A status command (`list`, `health`) starts the gateway as it is:
            // the CLI and the server move to a staged release together, with
            // the next command that acts.
            let leave_env = meshy_dcc_updater::leave_staged::helper_env();
            let idle_timeout_secs = args.idle_timeout_secs();
            let applied_server_update = if leave_env.is_none() {
                apply_staged_server_update(&exe)
            } else {
                false
            };
            let mut cmd_args = ensure::gateway_command_args(
                &args.host,
                args.port,
                args.name.as_deref(),
                &args.remote_host,
                args.remote_port,
                idle_timeout_secs,
            );
            cmd_args.extend(launch_flags.args());
            let mut context = ensure::GatewayLaunchContext::gateway(
                &args.host,
                args.port,
                &args.remote_host,
                args.remote_port,
                idle_timeout_secs,
            );
            if leave_env.is_some() {
                context.leaves_staged_update = Some(true);
            }
            let mut spawn_env: Vec<(&str, &str)> = leave_env.as_slice().to_vec();
            if applied_server_update {
                spawn_env.push(("MESHY_DCC_UPDATE_JUST_APPLIED", "1"));
            }
            // The service would apply a staged release that this command leaves
            // in place, so then the gateway is launched here.
            let leaves_stage = leave_env.is_some()
                && exe
                    .update_binary
                    .is_some_and(|name| meshy_dcc_updater::staged_update_pending(name, &exe.path));
            // The gateway reads what a killed restart left behind by itself, but
            // a service that sets it otherwise must not run it.
            let flags = launch_flags
                .clone()
                .or(LaunchFlags::from_env())
                .or(ensure::restart_options::kept(&args.registry_dir, args.port));
            let service = (!leaves_stage)
                .then(|| start_registered_service(&exe.path, &args.registry_dir, &context, &flags))
                .flatten();
            let explain_telemetry = service.is_none()
                && !leaves_stage
                && only_telemetry_keeps_service_out(
                    &exe.path,
                    &args.registry_dir,
                    &context,
                    &flags,
                );
            let launch = match service {
                Some(_) => None,
                None => Some(ensure::spawn_detached_gateway_with_env(
                    &exe.path,
                    &cmd_args,
                    &args.registry_dir,
                    context,
                    &spawn_env,
                )?),
            };

            let ready = ensure::wait_gateway_ready_with_diagnostics(
                &args.host,
                args.port,
                Duration::from_secs(ensure::resolve_ensure_timeout_secs(args.wait_timeout_secs)),
                ensure::GatewayReadyDiagnostics {
                    registry_dir: Some(&args.registry_dir),
                    launch_lock: Some(&lock_path),
                    launch: launch.as_ref(),
                    started: Some(started),
                    gateway_idle_timeout_secs: Some(idle_timeout_secs),
                    remote_host: Some(&args.remote_host),
                    remote_port: Some(args.remote_port),
                    service: service.as_ref(),
                },
            )
            .await;
            if let Err(error) = ready {
                return Err(start_failure(&args.host, args.port, &error).await);
            }

            // Release lock after gateway is confirmed ready.
            drop(_lock);
            if explain_telemetry {
                // stdout may be JSON.
                eprintln!("{TELEMETRY_HINT}");
            }

            // Write PID file so stop/status commands can find the process. The
            // service gets a new PID whenever the OS restarts it, so its
            // registry row is what names it.
            let pid = match &launch {
                Some(launch) => {
                    if let Some(ref pidfile) = args.pidfile {
                        ensure::write_pidfile(pidfile, launch.pid)?;
                    }
                    Some(launch.pid)
                }
                None => {
                    ensure::remove_pidfile(args.pidfile.as_deref());
                    service.and_then(|service| service.pid())
                }
            };

            Ok(ensure_result(args, false, pid, Some(exe.path)))
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another process holds the launch lock — wait for its winner to
            // finish and check whether the gateway becomes healthy (mirrors
            // Python `_wait_gateway_ready` on lock-loser path).
            let timeout =
                Duration::from_secs(ensure::resolve_ensure_timeout_secs(args.wait_timeout_secs));
            let ready = ensure::wait_gateway_ready_with_diagnostics(
                &args.host,
                args.port,
                timeout,
                ensure::GatewayReadyDiagnostics {
                    registry_dir: Some(&args.registry_dir),
                    launch_lock: Some(&lock_path),
                    launch: None,
                    started: Some(started),
                    gateway_idle_timeout_secs: args.gateway_idle_timeout_secs,
                    remote_host: Some(&args.remote_host),
                    remote_port: Some(args.remote_port),
                    service: None,
                },
            )
            .await;
            if let Err(error) = ready {
                return Err(start_failure(&args.host, args.port, &error).await);
            }
            Ok(ensure_result(
                args,
                true,
                ensure::read_pid_from_pidfile(args.pidfile.as_deref()),
                args.gateway_bin.clone(),
            ))
        }
        Err(err) => {
            Err(err).with_context(|| format!("creating launch lock {}", lock_path.display()))?
        }
    }
}

/// The refusal when another program holds the port, so nobody waits for a
/// gateway that cannot get it. Looks twice: an app that serves the gateway
/// itself may accept connections a moment before it answers.
async fn port_taken(host: &str, port: u16) -> Option<anyhow::Error> {
    // Windows takes seconds to refuse a connection to a free port.
    if ensure::listener_pids_on_port(port).is_empty() {
        return None;
    }
    for wait in [Duration::from_secs(1), Duration::ZERO] {
        let found = inspect_port(host, port).await;
        if found.state != PortState::OtherProgram {
            return None;
        }
        if wait.is_zero() {
            return Some(not_started(port, found, None));
        }
        tokio::time::sleep(wait).await;
    }
    None
}

/// The error for a gateway that did not come up.
async fn start_failure(host: &str, port: u16, error: &anyhow::Error) -> anyhow::Error {
    not_started(port, inspect_port(host, port).await, Some(error))
}

/// What a person can act on is the message; the wait's own account of what
/// happened goes in `details`.
fn not_started(port: u16, found: PortUse, error: Option<&anyhow::Error>) -> anyhow::Error {
    let (reason, message) = match (found.state, found.message) {
        (PortState::OtherProgram, Some(message)) => ("port_in_use", message),
        (PortState::MeshyDccNotResponding, Some(message)) => ("gateway_not_responding", message),
        _ => (
            "gateway_not_started",
            "The Meshy DCC service did not start. Run `meshy-dcc doctor` to see why.".to_string(),
        ),
    };
    Refusal::new(RefusalKind::Unavailable, reason, message)
        .with_details(serde_json::json!({
            "port": port,
            "holders": found.holders,
            "diagnostics": error.map(|error| format!("{error:#}")),
        }))
        .into()
}

fn ensure_result(
    args: &EnsureGatewayArgs,
    already_running: bool,
    pid: Option<u32>,
    launch_binary: Option<PathBuf>,
) -> EnsureResult {
    EnsureResult {
        host: args.host.clone(),
        port: args.port,
        already_running,
        pid,
        registry_dir: args.registry_dir.clone(),
        pidfile: args.pidfile.clone(),
        launch_binary,
        cli_version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

// ── Binary resolution (CLI-specific: uses gateway_discovery) ────────────────

struct GatewayExecutable {
    discovered_path: PathBuf,
    path: PathBuf,
    update_binary: Option<&'static str>,
}

async fn resolve_gateway_bin(args: &EnsureGatewayArgs) -> anyhow::Result<GatewayExecutable> {
    use super::gateway_discovery::GATEWAY_BINARY_NAME;
    use super::update::CLI_BINARY_NAME;

    let executable = gateway_discovery::resolve_gateway_bin(args.gateway_bin.as_ref()).await?;
    let path = super::current_exe::resolve(&executable);
    // Keep the role of a standard link name even when its target is versioned.
    let update_binary = [&executable, &path].into_iter().find_map(|candidate| {
        match candidate.file_stem().and_then(|stem| stem.to_str()) {
            Some(GATEWAY_BINARY_NAME) => Some(GATEWAY_BINARY_NAME),
            Some(CLI_BINARY_NAME) => Some(CLI_BINARY_NAME),
            _ => None,
        }
    });
    Ok(GatewayExecutable {
        discovered_path: executable,
        path,
        update_binary,
    })
}

/// Apply a staged `meshy-dcc-server` update before starting it, while no
/// gateway runs that file. The server applies its own stage when it starts,
/// but on Windows a 0.2.1 server cannot delete its own old image, reports the
/// update as failed and keeps running the old version. Best effort: a stage
/// left here is still the server's to apply.
fn apply_staged_server_update(exe: &GatewayExecutable) -> bool {
    let name = gateway_discovery::GATEWAY_BINARY_NAME;
    if exe.update_binary != Some(name) || crate::application::package_manager::detect().is_some() {
        return false;
    }
    match meshy_dcc_updater::apply_staged_binary_update_for(name, &exe.path) {
        Ok(applied) => applied,
        Err(error) => {
            eprintln!("warning: could not apply the staged meshy-dcc-server update: {error}");
            false
        }
    }
}

// ── Re-exports for convenience ──────────────────────────────────────────────

pub use ensure::{
    default_registry_dir, gateway_health_ok, is_process_alive, listener_pids_on_port,
    read_pid_from_pidfile, remove_pidfile, stop_process,
};

#[cfg(test)]
mod tests {
    use super::*;

    /// The launcher shows the message alone, so it has to say which it was.
    #[test]
    fn a_failed_start_says_whether_the_port_is_taken() {
        let refusal = |state, message: Option<&str>| {
            let found = PortUse {
                state,
                holders: Vec::new(),
                message: message.map(str::to_owned),
            };
            not_started(19765, found, Some(&anyhow::anyhow!("timed out")))
                .downcast::<Refusal>()
                .unwrap()
        };
        let taken = refusal(PortState::OtherProgram, Some("Port 19765 is in use"));
        assert_eq!(taken.reason, "port_in_use");
        assert_eq!(taken.message, "Port 19765 is in use");
        let absent = refusal(PortState::Free, None);
        assert_eq!(absent.reason, "gateway_not_started");
        assert!(
            absent.message.contains("did not start"),
            "{}",
            absent.message
        );
    }

    #[test]
    fn test_gateway_command_args_minimal() {
        let argv: Vec<String> =
            ensure::gateway_command_args("127.0.0.1", 19765, None, "0.0.0.0", 59765, 30)
                .into_iter()
                .map(|s| s.to_string_lossy().to_string())
                .collect();
        assert!(argv[0] == "gateway");
        assert!(argv.contains(&"--port".to_string()));
        assert!(argv.contains(&"19765".to_string()));
    }

    #[test]
    fn test_default_registry_dir_is_not_empty() {
        let dir = default_registry_dir().unwrap();
        assert!(!dir.as_os_str().is_empty());
        assert!(dir.is_absolute());
    }
}
