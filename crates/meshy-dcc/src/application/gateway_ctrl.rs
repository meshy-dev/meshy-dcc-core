//! Gateway lifecycle commands: start, stop, status.
//!
//! Wraps `gateway_ensure` for `start` and adds PID-based stop/status.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use meshy_dcc_gateway_ensure::launch_flags::{LAUNCH_FLAGS_METADATA, LaunchFlags};
use meshy_dcc_gateway_ensure::open_apps;
use meshy_dcc_gateway_ensure::port_use::inspect_port;
use meshy_dcc_gateway_ensure::registered_service::registered_service;
use meshy_dcc_gateway_ensure::{LaunchLock, lock_launches_for_restart, restart_options};
use meshy_dcc_lifecycle::application::local_instance::transition_snapshot;
use meshy_dcc_transport::discovery::file_registry::{FileRegistry, RegistrySnapshot};
use meshy_dcc_transport::discovery::types::{GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry};
use serde::Serialize;
use serde_json::Value;

use crate::application::gateway_ensure;
use crate::domain::rest::Endpoint;

/// Parameters shared across `start`, `stop`, and `status`.
#[derive(Debug, Clone)]
pub struct GatewayCtrlArgs {
    pub host: String,
    pub port: u16,
    pub registry_dir: PathBuf,
    pub pidfile: PathBuf,
    /// Used only by `start`.
    pub start_opts: Option<GatewayStartOpts>,
}

#[derive(Debug, Clone)]
pub struct GatewayStartOpts {
    pub name: Option<String>,
    pub remote_host: String,
    pub remote_port: u16,
    pub gateway_idle_timeout_secs: u64,
    pub gateway_bin: Option<PathBuf>,
    pub wait_timeout_secs: u64,
    /// On/off options of the gateway a restart replaces.
    pub launch_flags: LaunchFlags,
}

#[derive(Debug, Clone, Serialize)]
pub struct GatewayStatus {
    pub host: String,
    pub port: u16,
    pub health_url: String,
    pub healthy: bool,
    pub pid: Option<u32>,
    pub alive: bool,
    pub running: bool,
    pub registry_dir: PathBuf,
    pub pidfile: PathBuf,
    pub cli_version: String,
}

#[derive(Debug, Clone)]
pub struct GatewayDaemonStartRequest {
    pub host: String,
    pub port: u16,
    pub name: Option<String>,
    pub registry_dir: Option<PathBuf>,
    pub remote_host: String,
    pub remote_port: u16,
    pub gateway_idle_timeout_secs: u64,
    pub gateway_bin: Option<PathBuf>,
    pub wait_timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct GatewayDaemonStopRequest {
    pub host: String,
    pub port: u16,
    pub registry_dir: Option<PathBuf>,
    pub wait_timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct GatewayDaemonStatusRequest {
    pub host: String,
    pub port: u16,
    pub registry_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub enum GatewayDaemonRequest {
    Start(GatewayDaemonStartRequest),
    Restart {
        start: GatewayDaemonStartRequest,
        stop_timeout_secs: u64,
    },
    Stop(GatewayDaemonStopRequest),
    Status(GatewayDaemonStatusRequest),
}

/// Start the gateway (ensure it's running; alias for `ensure`).
pub async fn gateway_start(args: &GatewayCtrlArgs) -> anyhow::Result<gateway_ensure::EnsureResult> {
    gateway_start_with_lock(args, None).await
}

async fn gateway_start_with_lock(
    args: &GatewayCtrlArgs,
    held: Option<LaunchLock>,
) -> anyhow::Result<gateway_ensure::EnsureResult> {
    let start = args.start_opts.as_ref().context("start options required")?;
    let ensure_args = gateway_ensure::EnsureGatewayArgs {
        host: args.host.clone(),
        port: args.port,
        name: start.name.clone(),
        registry_dir: args.registry_dir.clone(),
        remote_host: start.remote_host.clone(),
        remote_port: start.remote_port,
        gateway_idle_timeout_secs: Some(start.gateway_idle_timeout_secs),
        gateway_bin: start.gateway_bin.clone(),
        wait_timeout_secs: start.wait_timeout_secs,
        allow_staged_restart: true,
        launch_flags: start.launch_flags.clone(),
        pidfile: Some(args.pidfile.clone()),
    };
    gateway_ensure::ensure_gateway_running_with_lock(&ensure_args, held).await
}

/// Stop the gateway by sending a termination signal to the PID recorded
/// in the pidfile, then wait for the health endpoint to become unreachable.
pub async fn gateway_stop(
    args: &GatewayCtrlArgs,
    wait_timeout_secs: u64,
) -> anyhow::Result<GatewayStatus> {
    let status_before = gateway_status(args).await;
    if !status_before.running {
        return Ok(status_before);
    }

    let Some(pid) = status_before.pid else {
        anyhow::bail!(
            "refusing to stop healthy gateway at {host}:{port}: pidfile {pidfile} is missing or invalid",
            host = args.host,
            port = args.port,
            pidfile = args.pidfile.display()
        );
    };

    if !gateway_ensure::is_process_alive(pid) {
        anyhow::bail!(
            "refusing to stop healthy gateway at {host}:{port}: pidfile {pidfile} contains stale pid {pid}",
            host = args.host,
            port = args.port,
            pidfile = args.pidfile.display()
        );
    }

    verify_gateway_pid_ownership(args, pid)?;
    open_apps::check(Some(pid))?;
    gateway_ensure::stop_process(pid)?;
    // Wait for the health endpoint to go dark and the sentinel to go away. A
    // gateway still shutting down keeps its sentinel, and a successor that
    // sees it waits as a challenger instead of starting. (Not process exit
    // alone: a child of this CLI stays a zombie, which still looks alive on
    // macOS.) Once the process is gone, whatever answers is another gateway.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_timeout_secs);
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if !gateway_ensure::is_process_alive(pid)
            || (!gateway_ensure::gateway_health_ok(&args.host, args.port).await
                && !sentinel_holds(args, pid))
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!(
                "gateway at {host}:{port} did not stop within {wait_timeout_secs}s",
                host = args.host,
                port = args.port
            );
        }
    }

    prune_stopped_gateway_registry(args)?;
    gateway_ensure::remove_pidfile(Some(&args.pidfile));
    Ok(gateway_status(args).await)
}

/// `pid` still has a `__gateway__` sentinel for this endpoint, in this
/// registry or the transition registry.
fn sentinel_holds(args: &GatewayCtrlArgs, pid: u32) -> bool {
    let transition = meshy_dcc_paths::transition_registry_dir(&args.registry_dir);
    sentinel_holds_in(args, transition.as_deref(), pid)
}

/// Read only: a gateway an older CLI started keeps its sentinel in the
/// `transition` registry until it exits.
fn sentinel_holds_in(args: &GatewayCtrlArgs, transition: Option<&Path>, pid: u32) -> bool {
    sentinels_in(args, transition, pid).next().is_some()
}

fn sentinels_in(
    args: &GatewayCtrlArgs,
    transition: Option<&Path>,
    pid: u32,
) -> impl Iterator<Item = ServiceEntry> {
    FileRegistry::read_snapshot(&args.registry_dir)
        .ok()
        .into_iter()
        .chain(transition.and_then(transition_snapshot))
        .flat_map(|snapshot| snapshot.live.into_iter().chain(snapshot.dead))
        .filter(move |entry| {
            entry.dcc_type == GATEWAY_SENTINEL_DCC_TYPE
                && gateway_sentinel_targets(entry, &args.host, args.port)
                && gateway_sentinel_pid(entry) == Some(pid)
        })
}

/// The on/off options the gateway `pid` was started with, as its registry row
/// records them, here or in the transition registry.
pub(crate) fn recorded_launch_flags(registry_dir: &Path, pid: u32) -> LaunchFlags {
    let transition = meshy_dcc_paths::transition_registry_dir(registry_dir);
    recorded_launch_flags_in(registry_dir, transition.as_deref(), pid)
}

fn recorded_launch_flags_in(
    registry_dir: &Path,
    transition: Option<&Path>,
    pid: u32,
) -> LaunchFlags {
    FileRegistry::read_snapshot(registry_dir)
        .ok()
        .into_iter()
        .chain(transition.and_then(transition_snapshot))
        .flat_map(|snapshot| snapshot.live)
        .filter(|entry| {
            entry.dcc_type == GATEWAY_SENTINEL_DCC_TYPE && gateway_sentinel_pid(entry) == Some(pid)
        })
        .find_map(|entry| {
            Some(LaunchFlags::parse(
                entry.metadata.get(LAUNCH_FLAGS_METADATA)?,
            ))
        })
        .unwrap_or_default()
}

fn prune_stopped_gateway_registry(args: &GatewayCtrlArgs) -> anyhow::Result<usize> {
    let registry = FileRegistry::new(args.registry_dir.clone()).with_context(|| {
        format!(
            "opening gateway FileRegistry at {} after shutdown",
            args.registry_dir.display()
        )
    })?;
    let (_, evicted) = registry
        .read_alive()
        .context("pruning stopped gateway sentinel rows")?;
    Ok(evicted)
}

/// Query the gateway status: health check + PID liveness.
pub async fn gateway_status(args: &GatewayCtrlArgs) -> GatewayStatus {
    let healthy = gateway_ensure::gateway_health_ok(&args.host, args.port).await;
    let pid = resolve_gateway_pid(args, healthy);
    let alive = pid.is_some_and(gateway_ensure::is_process_alive);
    GatewayStatus {
        host: args.host.clone(),
        port: args.port,
        health_url: format!("http://{}:{}/health", args.host, args.port),
        healthy,
        pid,
        alive,
        running: healthy,
        registry_dir: args.registry_dir.clone(),
        pidfile: args.pidfile.clone(),
        cli_version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

fn resolve_gateway_pid(args: &GatewayCtrlArgs, healthy: bool) -> Option<u32> {
    resolve_gateway_pid_with(args, healthy, gateway_ensure::is_process_alive)
}

fn resolve_gateway_pid_with(
    args: &GatewayCtrlArgs,
    healthy: bool,
    is_alive: impl Fn(u32) -> bool + Copy,
) -> Option<u32> {
    let transition = meshy_dcc_paths::transition_registry_dir(&args.registry_dir);
    resolve_gateway_pid_in(args, transition.as_deref(), healthy, is_alive)
}

/// The live pid of the pidfile of `args`, else of the `transition` registry's
/// pidfile: a gateway an older CLI started keeps its pidfile and sentinel
/// there. A healthy endpoint without one is matched to the unique live
/// sentinel of `args.registry_dir`, else of `transition`; a stopped one keeps
/// the recorded pid. The transition registry is only read, and stopping a pid
/// found there still needs a sentinel that proves it owns the endpoint
/// ([`verify_gateway_pid_ownership_in`]). Files of the transition registry
/// are read only while they are private to this user
/// ([`meshy_dcc_paths::read_transition_file`]).
fn resolve_gateway_pid_in(
    args: &GatewayCtrlArgs,
    transition: Option<&Path>,
    healthy: bool,
    is_alive: impl Fn(u32) -> bool + Copy,
) -> Option<u32> {
    let pidfile_pid = gateway_ensure::read_pid_from_pidfile(Some(&args.pidfile));
    if pidfile_pid.is_some_and(is_alive) {
        return pidfile_pid;
    }
    let transition_pid = transition.and_then(|dir| {
        meshy_dcc_paths::read_transition_file(dir, &default_pidfile(dir))
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()
    });
    if !healthy {
        return transition_pid
            .filter(|pid| is_alive(*pid))
            .or(pidfile_pid)
            .or(transition_pid);
    }

    // Read-only: `gateway status` and `doctor` report on the registry, they do
    // not prune it.
    live_gateway_sentinel_pid(
        FileRegistry::read_snapshot(&args.registry_dir).ok(),
        args,
        is_alive,
    )
    .or_else(|| live_gateway_sentinel_pid(transition.and_then(transition_snapshot), args, is_alive))
    .or_else(|| transition_pid.filter(|pid| is_alive(*pid)))
    .or(pidfile_pid)
    .or(transition_pid)
}

fn live_gateway_sentinel_pid(
    snapshot: Option<RegistrySnapshot>,
    args: &GatewayCtrlArgs,
    is_alive: impl Fn(u32) -> bool,
) -> Option<u32> {
    let snapshot = snapshot?;
    let mut pids = snapshot
        .live
        .into_iter()
        .filter(|entry| entry.dcc_type == GATEWAY_SENTINEL_DCC_TYPE)
        .filter(|entry| gateway_sentinel_targets(entry, &args.host, args.port))
        .filter_map(|entry| gateway_sentinel_pid(&entry))
        .filter(|pid| is_alive(*pid))
        .collect::<Vec<_>>();
    pids.sort_unstable();
    pids.dedup();
    (pids.len() == 1).then(|| pids[0])
}

// Probe only on an explicit restart. A second client-only CLI can parse
// "gateway --help" too, but it has no daemon listener options.
#[cfg(not(feature = "gateway"))]
async fn verify_gateway_mode(binary: &Path) -> anyhow::Result<()> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    let executable = super::current_exe::resolve(binary);
    // Released desktop CLIs can apply a stage before printing help, even
    // with a leave-staged request. Give just the probe empty staging roots
    // on every platform, including the updater's temporary fallback.
    let scratch = tempfile::tempdir().context("creating a gateway probe directory")?;
    let mut child = tokio::process::Command::new(&executable)
        .args(["gateway", "--help"])
        .env("HOME", scratch.path())
        .env("XDG_DATA_HOME", scratch.path())
        .env("APPDATA", scratch.path())
        .env("TMPDIR", scratch.path())
        .env("TEMP", scratch.path())
        .env("TMP", scratch.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("could not check the replacement gateway")?;
    let probe = async {
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .expect("piped stdout")
            .take(64 * 1024)
            .read_to_end(&mut output)
            .await?;
        let help = String::from_utf8_lossy(&output);
        let supported = [
            "--host",
            "--port",
            "--remote-host",
            "--remote-port",
            "--gateway-idle-timeout-secs",
        ]
        .iter()
        .all(|flag| help.split_whitespace().any(|word| word == *flag));
        Ok::<_, std::io::Error>(child.wait().await?.success() && supported)
    };
    anyhow::ensure!(
        tokio::time::timeout(Duration::from_secs(10), probe)
            .await
            .context("replacement gateway check timed out")??,
        "{} cannot run gateway mode. Restart through the desktop installation that owns the gateway.",
        executable.display()
    );
    Ok(())
}

pub async fn run_gateway_daemon(request: GatewayDaemonRequest) -> anyhow::Result<Value> {
    match request {
        GatewayDaemonRequest::Start(start) => {
            let args = start.into_ctrl_args()?;
            Ok(serde_json::to_value(gateway_start(&args).await?)?)
        }
        GatewayDaemonRequest::Restart {
            start,
            stop_timeout_secs,
        } => {
            let mut args = start.into_ctrl_args()?;
            // Preflight the replacement binary BEFORE stopping a healthy gateway so
            // a client-only build or missing --gateway-bin never leaves a running
            // gateway offline.
            let configured_bin = args
                .start_opts
                .as_ref()
                .and_then(|opts| opts.gateway_bin.as_ref());
            let resolved_bin =
                crate::application::gateway_discovery::resolve_gateway_bin(configured_bin).await?;
            #[cfg(not(feature = "gateway"))]
            verify_gateway_mode(&resolved_bin).await?;
            let lock = lock_launches_for_restart(&args.registry_dir).await?;
            // Read while the old gateway still has its registry row.
            let running_pid = resolve_gateway_pid(&args, true);
            let launch_flags = running_pid
                .map(|pid| recorded_launch_flags(&args.registry_dir, pid))
                .unwrap_or_default();
            if let Some(opts) = args.start_opts.as_mut() {
                opts.gateway_bin = Some(resolved_bin);
                opts.launch_flags = launch_flags.clone();
            }
            // Only for a gateway the stop below will accept.
            if let Some(pid) = running_pid
                && let Some(service) = registered_service(&args.host, args.port)
                && verify_gateway_pid_ownership(&args, pid).is_ok()
            {
                service.stop_standby(pid);
            }
            // For the next gateway, should this process be killed before it is up.
            restart_options::keep(&args.registry_dir, args.port, &launch_flags);
            let stopped = gateway_stop(&args, stop_timeout_secs)
                .await
                .inspect_err(|_| restart_options::forget(&args.registry_dir, args.port))?;
            let started = gateway_start_with_lock(&args, Some(lock)).await?;
            let mut result = serde_json::json!({
                "restarted": true,
                "stopped": stopped,
                "started": started,
            });
            if runs_here(&args, &started).await {
                restart_options::forget(&args.registry_dir, args.port);
            } else {
                result["restarted"] = false.into();
                result["reason"] = ANOTHER_GATEWAY.into();
                result["message"] = another_gateway(&args, &launch_flags).await.into();
            }
            Ok(result)
        }
        GatewayDaemonRequest::Stop(stop) => {
            let args = gateway_ctrl_args(stop.host, stop.port, stop.registry_dir, None)?;
            let stopped = gateway_stop(&args, stop.wait_timeout_secs).await?;
            // Stopped for good, so the next one starts afresh.
            restart_options::forget(&args.registry_dir, args.port);
            Ok(serde_json::to_value(stopped)?)
        }
        GatewayDaemonRequest::Status(status) => {
            let args = gateway_ctrl_args(status.host, status.port, status.registry_dir, None)?;
            Ok(serde_json::to_value(gateway_status(&args).await)?)
        }
    }
}

/// `reason` of a restart after which some other gateway has the port.
pub const ANOTHER_GATEWAY: &str = "another_gateway_answers";

/// Whether the gateway that answers now is the one `started` launched. One an
/// app hosts, or one with another registry, does not wait for the launch lock
/// and can take the port while the old gateway is gone.
async fn runs_here(args: &GatewayCtrlArgs, started: &gateway_ensure::EnsureResult) -> bool {
    if started.already_running {
        return false;
    }
    let Some(pid) = started.pid else {
        return true;
    };
    // A gateway records itself before it answers, but a read can fail while
    // another process replaces the file.
    let transition = meshy_dcc_paths::transition_registry_dir(&args.registry_dir);
    let serves = |entry: ServiceEntry| {
        // One that only waits for the port has a row too.
        entry.metadata.get("gateway_role").map(String::as_str) != Some("challenger")
    };
    for _ in 0..3 {
        if sentinels_in(args, transition.as_deref(), pid).any(serves) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    gateway_ensure::listener_pids_on_port(args.port).contains(&pid)
}

/// What to tell the user when [`runs_here`] says no.
async fn another_gateway(args: &GatewayCtrlArgs, flags: &LaunchFlags) -> String {
    let port = args.port;
    let holder = inspect_port(&args.host, port).await.holders.pop();
    let who = holder.map_or_else(String::new, |holder| {
        let name = holder.name.unwrap_or_else(|| "a program".to_string());
        format!(" ({name}, process {})", holder.pid)
    });
    let options = flags.metadata();
    let lost = match options.is_empty() {
        true => String::new(),
        false => format!(" It does not have the options of the old one: {options}."),
    };
    let start = start_command(args, &options);
    format!(
        "The gateway stopped, but another one that this command did not start{who} now answers \
         on port {port}.{lost} Quit that program, then run `{start}`."
    )
}

/// The command that starts the gateway of `args` with `options`.
fn start_command(args: &GatewayCtrlArgs, options: &str) -> String {
    let mut command = format!("meshy-dcc gateway --daemon --port {}", args.port);
    if args.host != "127.0.0.1" {
        command.push_str(&format!(" --host {}", args.host));
    }
    if gateway_ensure::default_registry_dir().ok().as_ref() != Some(&args.registry_dir) {
        command.push_str(&format!(
            " --registry-dir \"{}\"",
            args.registry_dir.display()
        ));
    }
    if !options.is_empty() {
        command.push_str(&format!(" {options}"));
    }
    command
}

pub async fn ensure_local_gateway_for_endpoint(
    endpoint: &Endpoint,
    gateway_bin: Option<PathBuf>,
    wait_timeout_secs: u64,
    allow_staged_restart: bool,
) -> anyhow::Result<Option<gateway_ensure::EnsureResult>> {
    let Some((host, port)) = local_auto_gateway_target(endpoint) else {
        return Ok(None);
    };

    let registry_dir = gateway_ensure::default_registry_dir()?;
    let pidfile = default_pidfile(&registry_dir);
    let args = gateway_ensure::EnsureGatewayArgs {
        host,
        port,
        name: env_string("MESHY_DCC_GATEWAY_NAME")
            .or_else(|| Some("meshy-dcc-gateway".to_string())),
        registry_dir,
        remote_host: env_string("MESHY_DCC_GATEWAY_REMOTE_HOST")
            .unwrap_or_else(|| "127.0.0.1".to_string()),
        remote_port: env_u16("MESHY_DCC_GATEWAY_REMOTE_PORT").unwrap_or(0),
        gateway_idle_timeout_secs: env_u64("MESHY_DCC_GATEWAY_IDLE_TIMEOUT_SECS"),
        gateway_bin,
        wait_timeout_secs,
        allow_staged_restart,
        launch_flags: LaunchFlags::default(),
        pidfile: Some(pidfile),
    };

    Ok(Some(gateway_ensure::ensure_gateway_running(&args).await?))
}

pub fn local_auto_gateway_target(endpoint: &Endpoint) -> Option<(String, u16)> {
    let parsed = reqwest::Url::parse(&endpoint.base_url).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    let host = parsed.host_str()?;
    let host = if host.eq_ignore_ascii_case("localhost") {
        "127.0.0.1"
    } else {
        host
    };
    if !matches!(host, "127.0.0.1" | "0.0.0.0") {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    Some((host.to_string(), port))
}

/// Build the default PID file path under the registry directory.
pub fn default_pidfile(registry_dir: &std::path::Path) -> PathBuf {
    registry_dir.join("gateway.pid")
}

pub fn gateway_ctrl_args(
    host: String,
    port: u16,
    registry_dir: Option<PathBuf>,
    start_opts: Option<GatewayStartOpts>,
) -> anyhow::Result<GatewayCtrlArgs> {
    let registry_dir = match registry_dir {
        Some(dir) => dir,
        None => gateway_ensure::default_registry_dir()?,
    };
    let pidfile = default_pidfile(&registry_dir);
    Ok(GatewayCtrlArgs {
        host,
        port,
        registry_dir,
        pidfile,
        start_opts,
    })
}

fn verify_gateway_pid_ownership(args: &GatewayCtrlArgs, pid: u32) -> anyhow::Result<()> {
    let transition = meshy_dcc_paths::transition_registry_dir(&args.registry_dir);
    verify_gateway_pid_ownership_in(
        args,
        transition.as_deref(),
        pid,
        gateway_ensure::listener_pids_on_port,
    )
}

/// Like the registry of `args`, a live sentinel in the `transition` registry
/// (read only, and only while it is private to this user) proves `pid` owns
/// the endpoint, as long as `listeners` (the pids listening on the
/// endpoint's port) include `pid`.
fn verify_gateway_pid_ownership_in(
    args: &GatewayCtrlArgs,
    transition: Option<&Path>,
    pid: u32,
    listeners: impl Fn(u16) -> Vec<u32>,
) -> anyhow::Result<()> {
    let proves = |entry: &ServiceEntry| {
        entry.dcc_type == GATEWAY_SENTINEL_DCC_TYPE
            && gateway_sentinel_targets(entry, &args.host, args.port)
            && gateway_sentinel_pid(entry) == Some(pid)
    };
    let mut not_listening = None;
    if let Some(dir) = transition
        && transition_snapshot(dir).is_some_and(|snapshot| snapshot.live.iter().any(proves))
    {
        let listening = listeners(args.port);
        if listening.contains(&pid) {
            return Ok(());
        }
        not_listening = Some((dir, listening));
    }
    let registry = FileRegistry::new(args.registry_dir.clone()).with_context(|| {
        format!(
            "opening gateway FileRegistry at {}",
            args.registry_dir.display()
        )
    })?;
    let (entries, _) = registry
        .read_alive()
        .context("reading live gateway sentinel rows")?;
    let sentinels: Vec<_> = entries
        .into_iter()
        .filter(|entry| entry.dcc_type == GATEWAY_SENTINEL_DCC_TYPE)
        .collect();

    if sentinels
        .iter()
        .filter(|entry| gateway_sentinel_targets(entry, &args.host, args.port))
        .any(|entry| gateway_sentinel_pid(entry) == Some(pid))
    {
        return Ok(());
    }

    if let Some((dir, listening)) = not_listening {
        anyhow::bail!(
            "refusing to stop gateway at {host}:{port}: pid {pid} holds the gateway sentinel in the previous registry {dir}, but it does not listen on port {port} (listening pids: {listening:?}). Stop the gateway process yourself once you have checked which one it is",
            host = args.host,
            port = args.port,
            dir = dir.display(),
        );
    }

    let observed = if sentinels.is_empty() {
        "none".to_string()
    } else {
        sentinels
            .iter()
            .map(gateway_sentinel_summary)
            .collect::<Vec<_>>()
            .join(", ")
    };
    anyhow::bail!(
        "refusing to stop gateway at {host}:{port}: pidfile {pidfile} contains pid {pid}, but no live __gateway__ sentinel proves that PID owns this healthy endpoint. This usually means a stale pidfile or PID reuse; observed sentinels: {observed}",
        host = args.host,
        port = args.port,
        pidfile = args.pidfile.display()
    )
}

pub(crate) fn gateway_sentinel_targets(entry: &ServiceEntry, host: &str, port: u16) -> bool {
    if entry.port == port && gateway_hosts_match(&entry.host, host) {
        return true;
    }
    entry
        .metadata
        .get("gateway_health_url")
        .is_some_and(|url| gateway_health_url_targets(url, host, port))
}

fn gateway_health_url_targets(url: &str, host: &str, port: u16) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "http"
        && parsed.path() == "/health"
        && parsed.port_or_known_default() == Some(port)
        && parsed
            .host_str()
            .is_some_and(|actual| gateway_hosts_match(actual, host))
}

fn gateway_hosts_match(actual: &str, expected: &str) -> bool {
    actual.eq_ignore_ascii_case(expected)
        || (is_local_gateway_host(actual) && is_local_gateway_host(expected))
}

fn is_local_gateway_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0"
    )
}

pub(crate) fn gateway_sentinel_pid(entry: &ServiceEntry) -> Option<u32> {
    entry
        .metadata
        .get("gateway_process_pid")
        .and_then(|value| value.parse::<u32>().ok())
        .or(entry.pid)
}

fn gateway_sentinel_summary(entry: &ServiceEntry) -> String {
    format!(
        "{}:{} pid={} health_url={}",
        entry.host,
        entry.port,
        gateway_sentinel_pid(entry)
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "unknown".to_string()),
        entry
            .metadata
            .get("gateway_health_url")
            .map(String::as_str)
            .unwrap_or("unknown")
    )
}

impl GatewayDaemonStartRequest {
    fn into_ctrl_args(self) -> anyhow::Result<GatewayCtrlArgs> {
        let start_opts = GatewayStartOpts {
            name: self.name,
            remote_host: self.remote_host,
            remote_port: self.remote_port,
            gateway_idle_timeout_secs: self.gateway_idle_timeout_secs,
            gateway_bin: self.gateway_bin,
            wait_timeout_secs: self.wait_timeout_secs,
            launch_flags: LaunchFlags::default(),
        };
        gateway_ctrl_args(self.host, self.port, self.registry_dir, Some(start_opts))
    }
}

fn env_string(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_u16(name: &str) -> Option<u16> {
    env_string(name).and_then(|value| value.parse::<u16>().ok())
}

fn env_u64(name: &str) -> Option<u64> {
    env_string(name).and_then(|value| value.parse::<u64>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshy_dcc_transport::discovery::file_registry::FileRegistry;

    #[test]
    fn the_suggested_start_keeps_the_address_and_registry() {
        let registry = PathBuf::from("/srv/my studio/registry");
        let mut args = gateway_ctrl_args("127.0.0.1".into(), 19884, Some(registry), None).unwrap();
        assert_eq!(
            start_command(&args, "--no-admin"),
            "meshy-dcc gateway --daemon --port 19884 \
             --registry-dir \"/srv/my studio/registry\" --no-admin"
        );
        args.registry_dir = gateway_ensure::default_registry_dir().unwrap();
        args.host = "0.0.0.0".into();
        assert_eq!(
            start_command(&args, ""),
            "meshy-dcc gateway --daemon --port 19884 --host 0.0.0.0"
        );
    }

    #[test]
    fn local_auto_gateway_target_accepts_loopback_http() {
        assert_eq!(
            local_auto_gateway_target(&Endpoint::new("http://localhost:19765")),
            Some(("127.0.0.1".to_string(), 19765))
        );
        assert_eq!(
            local_auto_gateway_target(&Endpoint::new("http://127.0.0.1:19001/")),
            Some(("127.0.0.1".to_string(), 19001))
        );
    }

    #[test]
    fn local_auto_gateway_target_rejects_remote_or_non_http_targets() {
        assert_eq!(
            local_auto_gateway_target(&Endpoint::new("https://127.0.0.1:19765")),
            None
        );
        assert_eq!(
            local_auto_gateway_target(&Endpoint::new("http://192.0.2.10:19765")),
            None
        );
    }

    #[test]
    fn gateway_pid_ownership_accepts_matching_live_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let args = gateway_ctrl_args(
            "127.0.0.1".to_string(),
            19765,
            Some(dir.path().to_path_buf()),
            None,
        )
        .unwrap();
        let pid = 42_424;
        let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", 19765);
        sentinel.metadata.insert(
            "gateway_health_url".to_string(),
            "http://127.0.0.1:19765/health".to_string(),
        );
        sentinel
            .metadata
            .insert("gateway_process_pid".to_string(), pid.to_string());
        let registry = FileRegistry::new(dir.path()).unwrap();
        registry.register(sentinel).unwrap();

        verify_gateway_pid_ownership(&args, pid).unwrap();
    }

    #[test]
    fn stopped_gateway_registry_prunes_dead_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let args = gateway_ctrl_args(
            "127.0.0.1".to_string(),
            19765,
            Some(dir.path().to_path_buf()),
            None,
        )
        .unwrap();
        let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", 19765);
        sentinel.pid = Some(u32::MAX);
        sentinel
            .metadata
            .insert("gateway_process_pid".to_string(), u32::MAX.to_string());
        let registry = FileRegistry::new(dir.path()).unwrap();
        registry.register(sentinel).unwrap();
        drop(registry);

        assert_eq!(prune_stopped_gateway_registry(&args).unwrap(), 1);
        let registry = FileRegistry::new(dir.path()).unwrap();
        assert!(
            registry
                .list_instances(GATEWAY_SENTINEL_DCC_TYPE)
                .is_empty()
        );
    }

    #[test]
    fn gateway_pid_ownership_rejects_stale_pidfile_pid() {
        let dir = tempfile::tempdir().unwrap();
        let args = gateway_ctrl_args(
            "127.0.0.1".to_string(),
            19765,
            Some(dir.path().to_path_buf()),
            None,
        )
        .unwrap();
        let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", 19765);
        sentinel.metadata.insert(
            "gateway_health_url".to_string(),
            "http://127.0.0.1:19765/health".to_string(),
        );
        sentinel
            .metadata
            .insert("gateway_process_pid".to_string(), "99".to_string());
        let registry = FileRegistry::new(dir.path()).unwrap();
        registry.register(sentinel).unwrap();

        let err = verify_gateway_pid_ownership(&args, 42).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("refusing to stop gateway"));
        assert!(message.contains("stale pidfile"));
        assert!(message.contains("PID reuse"));
    }

    #[test]
    fn gateway_pid_ownership_rejects_wrong_gateway_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let args = gateway_ctrl_args(
            "127.0.0.1".to_string(),
            19765,
            Some(dir.path().to_path_buf()),
            None,
        )
        .unwrap();
        let pid = 42;
        let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", 19766);
        sentinel.metadata.insert(
            "gateway_health_url".to_string(),
            "http://127.0.0.1:19766/health".to_string(),
        );
        sentinel
            .metadata
            .insert("gateway_process_pid".to_string(), pid.to_string());
        let registry = FileRegistry::new(dir.path()).unwrap();
        registry.register(sentinel).unwrap();

        let err = verify_gateway_pid_ownership(&args, pid).unwrap_err();
        assert!(err.to_string().contains("no live __gateway__ sentinel"));
    }

    #[test]
    fn gateway_pid_falls_back_to_unique_live_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let args = gateway_ctrl_args(
            "127.0.0.1".to_string(),
            19765,
            Some(dir.path().to_path_buf()),
            None,
        )
        .unwrap();
        let stale_pid = 42;
        std::fs::write(&args.pidfile, stale_pid.to_string()).unwrap();
        let pid = std::process::id();
        let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", 19765);
        sentinel.metadata.insert(
            "gateway_health_url".to_string(),
            "http://127.0.0.1:19765/health".to_string(),
        );
        sentinel
            .metadata
            .insert("gateway_process_pid".to_string(), pid.to_string());
        let registry = FileRegistry::new(dir.path()).unwrap();
        registry.register(sentinel).unwrap();

        assert_eq!(
            resolve_gateway_pid_with(&args, true, |candidate| candidate == pid),
            Some(pid)
        );
    }

    #[test]
    fn gateway_pid_keeps_stale_pid_without_matching_live_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let args = gateway_ctrl_args(
            "127.0.0.1".to_string(),
            19765,
            Some(dir.path().to_path_buf()),
            None,
        )
        .unwrap();
        let stale_pid = 42;
        std::fs::write(&args.pidfile, stale_pid.to_string()).unwrap();
        let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", 19766);
        sentinel.metadata.insert(
            "gateway_health_url".to_string(),
            "http://127.0.0.1:19766/health".to_string(),
        );
        sentinel.metadata.insert(
            "gateway_process_pid".to_string(),
            std::process::id().to_string(),
        );
        let registry = FileRegistry::new(dir.path()).unwrap();
        registry.register(sentinel).unwrap();

        assert_eq!(
            resolve_gateway_pid_with(&args, true, |candidate| candidate == std::process::id()),
            Some(stale_pid)
        );
    }

    /// `gateway status` and `doctor` resolve the gateway pid from the registry;
    /// that read must not evict the dead rows it passes over.
    #[test]
    fn gateway_pid_fallback_does_not_modify_the_registry() {
        let dir = tempfile::tempdir().unwrap();
        let args = gateway_ctrl_args(
            "127.0.0.1".to_string(),
            19765,
            Some(dir.path().to_path_buf()),
            None,
        )
        .unwrap();
        std::fs::write(&args.pidfile, "42").unwrap();
        let pid = std::process::id();
        let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", 19765);
        sentinel
            .metadata
            .insert("gateway_process_pid".to_string(), pid.to_string());
        let registry = FileRegistry::new(dir.path()).unwrap();
        registry.register(sentinel).unwrap();
        // A ghost row: its owner pid does not exist.
        let ghost = ServiceEntry::new("maya", "127.0.0.1", 18081).with_pid(u32::MAX);
        let services = dir.path().join("services.json");
        let mut rows: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(&services).unwrap()).unwrap();
        rows.push(serde_json::to_value(&ghost).unwrap());
        std::fs::write(&services, serde_json::to_vec_pretty(&rows).unwrap()).unwrap();
        let before = std::fs::read(&services).unwrap();
        let lock_before = std::fs::read(dir.path().join("services.lock")).unwrap();

        assert_eq!(
            resolve_gateway_pid_with(&args, true, |candidate| candidate == pid),
            Some(pid)
        );

        assert_eq!(std::fs::read(&services).unwrap(), before);
        assert_eq!(
            std::fs::read(dir.path().join("services.lock")).unwrap(),
            lock_before
        );
    }

    /// A gateway an older CLI started records its pidfile and sentinel in the
    /// transition registry; status and stop find it there without writing it.
    #[test]
    fn gateway_pid_and_ownership_fall_back_to_the_transition_registry() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("registry");
        let legacy = dir.path().join("legacy");
        let args =
            gateway_ctrl_args("127.0.0.1".to_string(), 19765, Some(primary.clone()), None).unwrap();
        let pid = std::process::id();
        let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", 19765);
        sentinel.metadata.insert(
            "gateway_health_url".to_string(),
            "http://127.0.0.1:19765/health".to_string(),
        );
        sentinel
            .metadata
            .insert("gateway_process_pid".to_string(), pid.to_string());
        let registry = FileRegistry::new(&legacy).unwrap();
        registry.register(sentinel).unwrap();
        std::fs::write(default_pidfile(&legacy), pid.to_string()).unwrap();
        let services = legacy.join("services.json");
        let before = std::fs::read(&services).unwrap();
        let alive = |candidate| candidate == pid;

        assert_eq!(resolve_gateway_pid_in(&args, None, true, alive), None);
        assert_eq!(
            resolve_gateway_pid_in(&args, Some(&legacy), true, alive),
            Some(pid)
        );
        assert!(verify_gateway_pid_ownership_in(&args, None, pid, |_| vec![pid]).is_err());
        verify_gateway_pid_ownership_in(&args, Some(&legacy), pid, |_| vec![pid]).unwrap();
        assert!(
            verify_gateway_pid_ownership_in(&args, Some(&legacy), pid + 1, |_| vec![pid + 1])
                .is_err()
        );
        assert_eq!(std::fs::read(&services).unwrap(), before);
    }

    /// Keep the returned registry: dropping it ends the row's owner.
    fn transition_sentinel(legacy: &Path, pid: u32) -> FileRegistry {
        let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", 19765);
        sentinel.metadata.insert(
            "gateway_health_url".to_string(),
            "http://127.0.0.1:19765/health".to_string(),
        );
        sentinel
            .metadata
            .insert("gateway_process_pid".to_string(), pid.to_string());
        let registry = FileRegistry::new(legacy).unwrap();
        registry.register(sentinel).unwrap();
        registry
    }

    /// Every file under `dir` with its contents.
    fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file())
            .map(|path| {
                let bytes = std::fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();
        files.sort();
        files
    }

    /// The pidfile an older CLI wrote in the transition registry names the
    /// gateway when this registry has neither pidfile nor sentinel, healthy
    /// or not; it is only read.
    #[test]
    fn gateway_pid_falls_back_to_the_transition_pidfile() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("registry");
        let legacy = dir.path().join("legacy");
        std::fs::create_dir_all(&legacy).unwrap();
        let args =
            gateway_ctrl_args("127.0.0.1".to_string(), 19765, Some(primary.clone()), None).unwrap();
        let pid = std::process::id();
        let alive = |candidate| candidate == pid;
        std::fs::write(default_pidfile(&legacy), pid.to_string()).unwrap();

        // Healthy, transition pidfile only.
        assert_eq!(
            resolve_gateway_pid_in(&args, Some(&legacy), true, alive),
            Some(pid)
        );
        // Not healthy, transition pidfile only.
        assert_eq!(
            resolve_gateway_pid_in(&args, Some(&legacy), false, alive),
            Some(pid)
        );
        // Not healthy, transition sentinel and pidfile.
        let _sentinel = transition_sentinel(&legacy, pid);
        let before = tree(&legacy);
        assert_eq!(
            resolve_gateway_pid_in(&args, Some(&legacy), false, alive),
            Some(pid)
        );
        // Stopping it still needs the sentinel to prove ownership.
        verify_gateway_pid_ownership_in(&args, Some(&legacy), pid, |_| vec![pid]).unwrap();
        assert_eq!(tree(&legacy), before);
        assert!(!primary.exists());

        // A dead pid there is reported only when this registry has no pidfile;
        // a live one is preferred over a dead one here.
        assert_eq!(
            resolve_gateway_pid_in(&args, Some(&legacy), false, |_| false),
            Some(pid)
        );
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::write(&args.pidfile, "42").unwrap();
        assert_eq!(
            resolve_gateway_pid_in(&args, Some(&legacy), false, |_| false),
            Some(42)
        );
        assert_eq!(
            resolve_gateway_pid_in(&args, Some(&legacy), false, alive),
            Some(pid)
        );
    }

    /// A sentinel in the transition registry proves that a pid owns the
    /// endpoint only while that pid listens on the endpoint's port, and only
    /// while the registry and the files read from it are private to this user.
    #[test]
    fn transition_sentinel_needs_a_listening_pid_and_a_private_registry() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("registry");
        let legacy = dir.path().join("legacy");
        let args =
            gateway_ctrl_args("127.0.0.1".to_string(), 19765, Some(primary.clone()), None).unwrap();
        let pid = std::process::id();
        let _sentinel = transition_sentinel(&legacy, pid);
        let listening = |port: u16| {
            assert_eq!(port, 19765);
            vec![pid]
        };
        verify_gateway_pid_ownership_in(&args, Some(&legacy), pid, listening).unwrap();
        for listeners in [vec![], vec![pid + 1]] {
            let error =
                verify_gateway_pid_ownership_in(&args, Some(&legacy), pid, |_| listeners.clone())
                    .expect_err("a pid that does not listen on the port is not stopped");
            assert!(format!("{error:#}").contains("listen"), "{error:#}");
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let chmod = |path: &Path, mode: u32| {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            let services = legacy.join("services.json");
            std::fs::write(default_pidfile(&legacy), pid.to_string()).unwrap();
            chmod(&legacy, 0o755);
            chmod(&services, 0o644);
            chmod(&default_pidfile(&legacy), 0o644);
            let alive = |candidate| candidate == pid;
            assert!(sentinel_holds_in(&args, Some(&legacy), pid));
            assert_eq!(
                resolve_gateway_pid_in(&args, Some(&legacy), false, alive),
                Some(pid)
            );
            for (path, open, private) in [
                (legacy.clone(), 0o777, 0o755),
                (services.clone(), 0o666, 0o644),
            ] {
                chmod(&path, open);
                assert!(
                    verify_gateway_pid_ownership_in(&args, Some(&legacy), pid, listening).is_err(),
                    "{} {open:o}",
                    path.display()
                );
                assert!(!sentinel_holds_in(&args, Some(&legacy), pid));
                chmod(&path, private);
            }
            chmod(&legacy, 0o777);
            assert_eq!(
                resolve_gateway_pid_in(&args, Some(&legacy), true, alive),
                None
            );
            chmod(&legacy, 0o755);
            chmod(&default_pidfile(&legacy), 0o666);
            assert_eq!(
                resolve_gateway_pid_in(&args, Some(&legacy), false, alive),
                None
            );
        }
    }

    /// `gateway stop` waits for the sentinel of a gateway an older CLI started
    /// to go away from the transition registry, without writing it.
    #[test]
    fn a_restart_reads_the_options_from_the_transition_registry_too() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("registry");
        let legacy = dir.path().join("legacy");
        let pid = std::process::id();
        let registry = FileRegistry::new(legacy.clone()).unwrap();
        let mut entry = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", 19765);
        entry.pid = Some(pid);
        entry
            .metadata
            .insert(LAUNCH_FLAGS_METADATA.into(), "--no-admin".into());
        registry.register(entry).unwrap();

        let read = |transition, pid| recorded_launch_flags_in(&primary, transition, pid).metadata();
        assert_eq!(read(Some(legacy.as_path()), pid), "--no-admin");
        assert_eq!(read(Some(legacy.as_path()), pid + 1), "");
        assert_eq!(read(None, pid), "");
    }

    #[test]
    fn stop_waits_on_the_transition_registry_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("registry");
        let legacy = dir.path().join("legacy");
        let args =
            gateway_ctrl_args("127.0.0.1".to_string(), 19765, Some(primary.clone()), None).unwrap();
        let pid = std::process::id();

        assert!(!sentinel_holds_in(&args, Some(&legacy), pid));
        let _sentinel = transition_sentinel(&legacy, pid);
        let before = tree(&legacy);
        assert!(!sentinel_holds_in(&args, None, pid));
        assert!(sentinel_holds_in(&args, Some(&legacy), pid));
        assert!(!sentinel_holds_in(&args, Some(&legacy), pid + 1));
        assert_eq!(tree(&legacy), before);
        assert!(!primary.exists());
    }

    #[tokio::test]
    async fn restart_preflight_keeps_healthy_gateway_running_when_replacement_unavailable() {
        use axum::{Json, Router, routing::get};

        let app = Router::new().route(
            "/health",
            get(|| async { Json(serde_json::json!({"ok": true, "service": "meshy-dcc-gateway"})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("registry");
        std::fs::create_dir_all(&registry).unwrap();
        let pid = std::process::id();
        std::fs::write(default_pidfile(&registry), pid.to_string()).unwrap();
        let file_registry = FileRegistry::new(registry.clone()).unwrap();
        let mut entry = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", port);
        entry.pid = Some(pid);
        file_registry.register(entry).unwrap();

        #[cfg(not(feature = "gateway"))]
        let gateway_bin = None;
        #[cfg(feature = "gateway")]
        let gateway_bin = Some(dir.path().join("missing-gateway-binary"));

        let err = run_gateway_daemon(GatewayDaemonRequest::Restart {
            start: GatewayDaemonStartRequest {
                host: "127.0.0.1".to_string(),
                port,
                name: None,
                registry_dir: Some(registry.clone()),
                remote_host: "127.0.0.1".to_string(),
                remote_port: 0,
                gateway_idle_timeout_secs: 0,
                gateway_bin,
                wait_timeout_secs: 5,
            },
            stop_timeout_secs: 5,
        })
        .await
        .expect_err("restart must refuse when no replacement gateway binary is available");

        #[cfg(not(feature = "gateway"))]
        {
            let refusal = err
                .downcast_ref::<crate::domain::refusal::Refusal>()
                .expect("client-only restart should return a structured Refusal");
            assert_eq!(refusal.reason, "feature_disabled");
        }
        #[cfg(feature = "gateway")]
        assert!(
            err.to_string()
                .contains("explicit gateway binary not found"),
            "unexpected error: {err:#}"
        );

        // The healthy gateway was never stopped during the failed preflight.
        assert!(
            gateway_ensure::gateway_health_ok("127.0.0.1", port).await,
            "healthy gateway must stay online after restart preflight failure"
        );
        assert!(default_pidfile(&registry).exists());
        server.abort();
    }
}
