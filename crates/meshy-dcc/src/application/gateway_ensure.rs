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
use serde::Serialize;

use super::gateway_discovery;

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
    pub gateway_idle_timeout_secs: u64,
    pub gateway_bin: Option<PathBuf>,
    pub wait_timeout_secs: u64,
    pub allow_staged_restart: bool,
    /// Optional path for the PID file written after a successful start.
    pub pidfile: Option<PathBuf>,
}

/// Ensure the gateway is reachable at `host:port`, launching it once if needed.
pub async fn ensure_gateway_running(args: &EnsureGatewayArgs) -> anyhow::Result<EnsureResult> {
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
    match ensure::acquire_launch_lock(&lock_path) {
        Ok(_lock) => {
            // Double-check after acquiring the lock (race protection).
            if ensure::gateway_health_ok(&args.host, args.port).await
                && !server_update::restart_left_behind_gateway(args, replacement_executable).await?
            {
                server_update::note_previous_registry_gateway(args, replacement_executable);
                return Ok(ensure_result(
                    args,
                    true,
                    ensure::read_pid_from_pidfile(args.pidfile.as_deref()),
                    args.gateway_bin.clone(),
                ));
            }

            let exe = replacement?;
            // A status command (`list`, `health`) starts the gateway as it is:
            // the CLI and the server move to a staged release together, with
            // the next command that acts.
            let leave_env = meshy_dcc_updater::leave_staged::helper_env();
            let applied_server_update = if leave_env.is_none() {
                apply_staged_server_update(&exe)
            } else {
                false
            };
            let cmd_args = ensure::gateway_command_args(
                &args.host,
                args.port,
                args.name.as_deref(),
                &args.remote_host,
                args.remote_port,
                args.gateway_idle_timeout_secs,
            );
            let mut context = ensure::GatewayLaunchContext::gateway(
                &args.host,
                args.port,
                &args.remote_host,
                args.remote_port,
                args.gateway_idle_timeout_secs,
            );
            if leave_env.is_some() {
                context.leaves_staged_update = Some(true);
            }
            let mut spawn_env: Vec<(&str, &str)> = leave_env.as_slice().to_vec();
            if applied_server_update {
                spawn_env.push(("MESHY_DCC_UPDATE_JUST_APPLIED", "1"));
            }
            let launch = ensure::spawn_detached_gateway_with_env(
                &exe.path,
                &cmd_args,
                &args.registry_dir,
                context,
                &spawn_env,
            )?;

            ensure::wait_gateway_ready_with_diagnostics(
                &args.host,
                args.port,
                Duration::from_secs(ensure::resolve_ensure_timeout_secs(args.wait_timeout_secs)),
                ensure::GatewayReadyDiagnostics {
                    registry_dir: Some(&args.registry_dir),
                    launch_lock: Some(&lock_path),
                    launch: Some(&launch),
                    started: Some(started),
                    gateway_idle_timeout_secs: Some(args.gateway_idle_timeout_secs),
                    remote_host: Some(&args.remote_host),
                    remote_port: Some(args.remote_port),
                },
            )
            .await?;

            // Release lock after gateway is confirmed ready.
            drop(_lock);

            // Write PID file so stop/status commands can find the process.
            if let Some(ref pidfile) = args.pidfile {
                ensure::write_pidfile(pidfile, launch.pid)?;
            }

            Ok(ensure_result(args, false, Some(launch.pid), Some(exe.path)))
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another process holds the launch lock — wait for its winner to
            // finish and check whether the gateway becomes healthy (mirrors
            // Python `_wait_gateway_ready` on lock-loser path).
            let timeout =
                Duration::from_secs(ensure::resolve_ensure_timeout_secs(args.wait_timeout_secs));
            ensure::wait_gateway_ready_with_diagnostics(
                &args.host,
                args.port,
                timeout,
                ensure::GatewayReadyDiagnostics {
                    registry_dir: Some(&args.registry_dir),
                    launch_lock: Some(&lock_path),
                    launch: None,
                    started: Some(started),
                    gateway_idle_timeout_secs: Some(args.gateway_idle_timeout_secs),
                    remote_host: Some(&args.remote_host),
                    remote_port: Some(args.remote_port),
                },
            )
            .await?;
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
