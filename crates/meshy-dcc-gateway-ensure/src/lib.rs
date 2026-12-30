//! Shared gateway ensure primitives.
//!
//! This crate provides the building blocks for gateway auto-launch in both
//! `meshy-dcc` and `meshy-dcc-sidecar`:
//!
//! - Health check probes (`/health` endpoint)
//! - HTTP clients for this computer that never use a proxy
//! - File-based launch lock with stale reclaim
//! - Detached process spawn (cross-platform)
//! - Gateway-ready polling
//! - PID file read/write/remove
//! - Cross-platform process liveness / termination
//!
//! The orchestrator-level `ensure_gateway_running` stays in each consumer
//! because CLI and sidecar have different lock-conflict behaviour and the
//! sidecar needs version-takeover logic (which depends on `meshy-dcc-gateway`).

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::Serialize;

pub mod identity;
pub mod idle_timeout;
pub mod launch_flags;
pub mod open_apps;
mod port_holders;
pub mod port_use;
pub mod registered_service;
pub mod restart_options;
pub mod systemd;
pub use meshy_dcc_updater::current_exe;

pub use port_holders::listener_pids_on_port;

// ── Constants ──────────────────────────────────────────────────────────────

/// How long to wait for a single `/health` probe before timing out.
pub const HEALTH_TIMEOUT: Duration = Duration::from_millis(600);

/// Default lock staleness: reclaim a lock file older than this.
pub const DEFAULT_LOCK_STALE_SECS: u64 = 30;

/// Env var that overrides the launch-lock staleness threshold (seconds).
pub const ENV_GATEWAY_LAUNCH_LOCK_STALE_SECS: &str = "MESHY_DCC_GATEWAY_LAUNCH_LOCK_STALE_SECS";

/// Env var that overrides the gateway-ensure wait timeout (seconds).
pub const ENV_GATEWAY_ENSURE_TIMEOUT_SECS: &str = "MESHY_DCC_GATEWAY_ENSURE_TIMEOUT_SECS";

/// Default ensure-wait timeout (15 s) when neither the caller nor the env var
/// provide a value.
pub const DEFAULT_ENSURE_TIMEOUT_SECS: u64 = 15;

/// How often a wait asks the OS again to start the registered service.
const SERVICE_START_INTERVAL: Duration = Duration::from_secs(2);

/// UI target selectors belong to one host process, never a child gateway or host.
pub const HOST_UI_TARGET_ENV: &[&str] = &[
    "MESHY_DCC_UI_CONTROL_PROCESS_ID",
    "MESHY_DCC_UI_CONTROL_WINDOW_HANDLE",
    "MESHY_DCC_UI_CONTROL_PROCESS_NAME",
    "MESHY_DCC_UI_CONTROL_WINDOW_TITLE",
    "MESHY_DCC_UI_CONTROL_DCC_TYPE",
];

/// Let a new process establish its own UI target without transferring its parent's.
/// Configuration, workspace context and lifecycle correlation remain inherited.
pub fn remove_inherited_host_ui_target(command: &mut Command) {
    for key in HOST_UI_TARGET_ENV {
        command.env_remove(key);
    }
}

/// Context recorded in gateway autolaunch manifests and wait-timeout errors.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GatewayLaunchContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway_idle_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_dcc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crate_version: Option<String>,
    /// A status command (`meshy-dcc list`, `health`) started this gateway and
    /// asked it to leave its staged update in place. The next command that
    /// acts restarts it once idle, so the update applies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leaves_staged_update: Option<bool>,
}

impl GatewayLaunchContext {
    pub fn gateway(
        host: &str,
        port: u16,
        remote_host: &str,
        remote_port: u16,
        gateway_idle_timeout_secs: u64,
    ) -> Self {
        Self {
            host: Some(host.to_string()),
            port: Some(port),
            remote_host: Some(remote_host.to_string()),
            remote_port: Some(remote_port),
            gateway_idle_timeout_secs: Some(gateway_idle_timeout_secs),
            ..Self::default()
        }
    }

    pub fn health_url(&self) -> Option<String> {
        match (self.host.as_deref(), self.port) {
            (Some(host), Some(port)) => Some(gateway_health_url(host, port)),
            _ => None,
        }
    }
}

/// Files and process details produced by a detached gateway launch.
#[derive(Debug, Clone)]
pub struct GatewayLaunchArtifacts {
    pub pid: u32,
    pub executable: PathBuf,
    pub args: Vec<OsString>,
    pub stdout_log: PathBuf,
    pub stderr_log: PathBuf,
    pub manifest_path: PathBuf,
    /// The launched process, so a wait can tell when it has already exited.
    pub child: Option<std::sync::Arc<std::sync::Mutex<std::process::Child>>>,
}

/// Extra context for a gateway-ready wait failure.
#[derive(Debug, Clone, Copy, Default)]
pub struct GatewayReadyDiagnostics<'a> {
    pub registry_dir: Option<&'a Path>,
    pub launch_lock: Option<&'a Path>,
    pub launch: Option<&'a GatewayLaunchArtifacts>,
    pub started: Option<Instant>,
    pub gateway_idle_timeout_secs: Option<u64>,
    pub remote_host: Option<&'a str>,
    pub remote_port: Option<u16>,
    /// The registered service the OS was asked to start, when it runs the
    /// gateway instead of `launch`.
    pub service: Option<&'a registered_service::RegisteredService>,
}

// ── Clients for this computer ──────────────────────────────────────────────

/// Addresses of this computer, which never go through a proxy.
const THIS_COMPUTER: &str = "127.0.0.0/8,::1,localhost";

/// A builder for HTTP clients for the gateway, DCC instances and their
/// health endpoints. A request for this computer never goes through a proxy,
/// which `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` would otherwise apply to
/// `127.0.0.1` too when `NO_PROXY` does not list it. A request for another
/// host, such as a gateway profile on another machine, uses the proxy those
/// variables give it, as reqwest's default does.
pub fn local_client_builder() -> reqwest::ClientBuilder {
    with_env_proxies(reqwest::Client::builder(), |name| std::env::var(name).ok())
}

/// The proxies reqwest would read from `var`, with this computer added to
/// their `NO_PROXY` list: none in a CGI script, else the scheme's own
/// variable, then `ALL_PROXY`.
fn with_env_proxies(
    builder: reqwest::ClientBuilder,
    var: impl Fn(&str) -> Option<String>,
) -> reqwest::ClientBuilder {
    let builder = builder.no_proxy();
    if var("REQUEST_METHOD").is_some() {
        return builder;
    }
    let first = |names: [&str; 2]| names.into_iter().find_map(&var);
    let bypass = match first(["NO_PROXY", "no_proxy"]) {
        Some(list) if !list.trim().is_empty() => format!("{list},{THIS_COMPUTER}"),
        _ => THIS_COMPUTER.to_string(),
    };
    // One proxy per scheme. Overlapping ones would let reqwest send the
    // credentials of a later proxy to the first one it connects to.
    let all = first(["ALL_PROXY", "all_proxy"]).filter(|url| usable_proxy(url));
    let pick = |names| first(names).filter(|url| usable_proxy(url)).or(all.clone());
    let proxies = [
        pick(["HTTP_PROXY", "http_proxy"]).and_then(|url| reqwest::Proxy::http(url).ok()),
        pick(["HTTPS_PROXY", "https_proxy"]).and_then(|url| reqwest::Proxy::https(url).ok()),
    ];
    proxies
        .into_iter()
        .flatten()
        .fold(builder, |builder, proxy| {
            builder.proxy(proxy.no_proxy(reqwest::NoProxy::from_string(&bypass)))
        })
}

/// Whether reqwest's default would use `raw` as a proxy: an HTTP, HTTPS or
/// SOCKS URL with a host, `http://` when it names no scheme. Anything else
/// leaves the scheme to `ALL_PROXY`.
fn usable_proxy(raw: &str) -> bool {
    let url = if raw.contains("://") {
        reqwest::Url::parse(raw)
    } else {
        reqwest::Url::parse(&format!("http://{raw}"))
    };
    url.is_ok_and(|url| {
        url.host_str().is_some_and(|host| !host.is_empty())
            && matches!(
                url.scheme(),
                "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
            )
    })
}

/// [`local_client_builder`] with reqwest's defaults otherwise.
///
/// # Panics
///
/// Like `reqwest::Client::new`, when the TLS backend cannot start.
#[must_use]
pub fn local_client() -> reqwest::Client {
    local_client_builder()
        .build()
        .expect("an HTTP client for this computer should build")
}

// ── Health check ───────────────────────────────────────────────────────────

/// Check whether a Meshy DCC gateway answers `/health`.
pub async fn gateway_health_ok(host: &str, port: u16) -> bool {
    gateway_health_ok_with_timeout(host, port, HEALTH_TIMEOUT).await
}

/// Check whether a Meshy DCC gateway answers `/health`, with a
/// caller-specified timeout. Another program's 200 does not count.
pub async fn gateway_health_ok_with_timeout(host: &str, port: u16, timeout: Duration) -> bool {
    let url = format!("http://{host}:{port}/health");
    // A gateway answers itself; another program could send this anywhere.
    let client = local_client_builder().redirect(reqwest::redirect::Policy::none());
    let client = match client.timeout(timeout).build() {
        Ok(c) => c,
        Err(_) => return false,
    };
    match client.get(url).send().await {
        Ok(resp) if resp.status().is_success() => resp
            .bytes()
            .await
            .is_ok_and(|body| identity::is_gateway_health(&body)),
        _ => false,
    }
}

/// Build the gateway `/health` URL used by diagnostics and probes.
pub fn gateway_health_url(host: &str, port: u16) -> String {
    format!("http://{host}:{port}/health")
}

// ── Launch lock ────────────────────────────────────────────────────────────

/// A file-based launch lock that is automatically removed on drop.
#[derive(Debug)]
pub struct LaunchLock {
    _file: File,
    path: PathBuf,
    /// Keeps the lock of a restart from looking stale while it is held.
    refresh: Option<tokio::task::AbortHandle>,
}

impl Drop for LaunchLock {
    fn drop(&mut self) {
        if let Some(refresh) = &self.refresh {
            refresh.abort();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The launch lock of `registry_dir` for a restart. Hold it from before the
/// old gateway stops until the new one answers: any command or connector that
/// finds no gateway starts one, without the options of the old gateway.
/// Waits for a launch that is under way; a lock left by a crash goes stale,
/// this one does not while it is held.
pub async fn lock_launches_for_restart(registry_dir: &Path) -> anyhow::Result<LaunchLock> {
    std::fs::create_dir_all(registry_dir)
        .with_context(|| format!("creating registry dir {}", registry_dir.display()))?;
    let path = registry_dir.join("gateway-launch.lock");
    let stale_after = gateway_launch_lock_stale_after();
    let deadline = Instant::now() + stale_after + Duration::from_secs(5);
    loop {
        match acquire_launch_lock(&path) {
            Ok(mut lock) => {
                let file = lock._file.try_clone().context("sharing the launch lock")?;
                let refresh = async move {
                    loop {
                        tokio::time::sleep(stale_after / 4).await;
                        let _ = file.set_modified(SystemTime::now());
                    }
                };
                lock.refresh = Some(tokio::spawn(refresh).abort_handle());
                return Ok(lock);
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::AlreadyExists && Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            // In our words: the system's are in its own language, which a
            // reader that takes the JSON for another encoding garbles.
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => anyhow::bail!(
                "the gateway was not restarted: another start of it has not finished; \
                 it still holds the launch lock {}",
                path.display()
            ),
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "the gateway was not restarted: taking the launch lock {}",
                        path.display()
                    )
                });
            }
        }
    }
}

/// Acquire the launch lock at `path`, using the default staleness threshold.
pub fn acquire_launch_lock(path: &Path) -> std::io::Result<LaunchLock> {
    acquire_launch_lock_with_stale(path, gateway_launch_lock_stale_after())
}

/// Acquire the launch lock at `path`, reclaiming locks older than `stale_after`.
pub fn acquire_launch_lock_with_stale(
    path: &Path,
    stale_after: Duration,
) -> std::io::Result<LaunchLock> {
    match create_launch_lock(path) {
        Ok(lock) => Ok(lock),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            if remove_stale_launch_lock(path, stale_after)? {
                create_launch_lock(path)
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

/// Create a new launch lock file (fails with `AlreadyExists` if one exists).
pub fn create_launch_lock(path: &Path) -> std::io::Result<LaunchLock> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map(|file| LaunchLock {
            _file: file,
            path: path.to_path_buf(),
            refresh: None,
        })
}

/// Read the launch lock staleness threshold from the env, falling back to
/// [`DEFAULT_LOCK_STALE_SECS`].
pub fn gateway_launch_lock_stale_after() -> Duration {
    std::env::var(ENV_GATEWAY_LAUNCH_LOCK_STALE_SECS)
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(DEFAULT_LOCK_STALE_SECS))
}

/// Attempt to remove a stale launch lock. Returns `Ok(true)` if the file was
/// removed, `Ok(false)` if it was not stale.
pub fn remove_stale_launch_lock(path: &Path, stale_after: Duration) -> std::io::Result<bool> {
    if !launch_lock_is_stale(path, stale_after)? {
        return Ok(false);
    }
    // Re-check immediately before unlinking (race protection).
    if !launch_lock_is_stale(path, stale_after)? {
        return Ok(false);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err),
    }
}

/// Check whether a launch lock file is older than `stale_after`.
pub fn launch_lock_is_stale(path: &Path, stale_after: Duration) -> std::io::Result<bool> {
    let modified = match std::fs::metadata(path) {
        Ok(meta) => meta.modified()?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(err),
    };
    let age = modified.elapsed().unwrap_or_default();
    Ok(age >= stale_after)
}

// ── Timeout resolution ─────────────────────────────────────────────────────

/// Resolve the effective ensure timeout: env var
/// `MESHY_DCC_GATEWAY_ENSURE_TIMEOUT_SECS` takes priority, then the
/// caller-supplied `explicit_secs`, then the crate default (15 s).
pub fn resolve_ensure_timeout_secs(explicit_secs: u64) -> u64 {
    std::env::var(ENV_GATEWAY_ENSURE_TIMEOUT_SECS)
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or({
            if explicit_secs > 0 {
                explicit_secs
            } else {
                DEFAULT_ENSURE_TIMEOUT_SECS
            }
        })
}

// ── Wait for ready ─────────────────────────────────────────────────────────

/// Poll the gateway `/health` endpoint until it responds successfully or the
/// `timeout` expires.
pub async fn wait_gateway_ready(host: &str, port: u16, timeout: Duration) -> anyhow::Result<()> {
    wait_gateway_ready_with_diagnostics(host, port, timeout, GatewayReadyDiagnostics::default())
        .await
}

/// Poll the gateway `/health` endpoint with extra failure diagnostics.
pub async fn wait_gateway_ready_with_diagnostics(
    host: &str,
    port: u16,
    timeout: Duration,
    diagnostics: GatewayReadyDiagnostics<'_>,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut asked = Instant::now();
    while Instant::now() < deadline {
        if gateway_health_ok(host, port).await {
            return Ok(());
        }
        // The first request does nothing while the service's previous process
        // is still exiting.
        if let Some(service) = diagnostics.service
            && asked.elapsed() >= SERVICE_START_INTERVAL
        {
            service.start();
            asked = Instant::now();
        }
        // A gateway that already exited will never answer; stop waiting.
        if let Some(status) = diagnostics.launch.and_then(launched_process_exit) {
            anyhow::bail!(
                "gateway process exited ({status}) before it became healthy; {}",
                gateway_ready_timeout_message(host, port, timeout, diagnostics)
            );
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    anyhow::bail!(
        "{}",
        gateway_ready_timeout_message(host, port, timeout, diagnostics)
    )
}

/// Exit status of the launched gateway, if it has exited already.
fn launched_process_exit(launch: &GatewayLaunchArtifacts) -> Option<std::process::ExitStatus> {
    launch
        .child
        .as_ref()?
        .lock()
        .ok()?
        .try_wait()
        .ok()
        .flatten()
}

/// Build the detailed timeout message used by wait helpers.
pub fn gateway_ready_timeout_message(
    host: &str,
    port: u16,
    timeout: Duration,
    diagnostics: GatewayReadyDiagnostics<'_>,
) -> String {
    let mut parts = vec![format!(
        "gateway did not become healthy at {} within {:?}",
        gateway_health_url(host, port),
        timeout
    )];
    if let Some(started) = diagnostics.started {
        parts.push(format!("elapsed_ms={}", started.elapsed().as_millis()));
    }
    if let Some(registry_dir) = diagnostics.registry_dir {
        parts.push(format!("registry_dir={}", registry_dir.display()));
    }
    if let Some(lock_path) = diagnostics.launch_lock {
        parts.push(format!("launch_lock={}", lock_path.display()));
        parts.push(format!("launch_lock_exists={}", lock_path.exists()));
    }
    if let Some(idle_timeout) = diagnostics.gateway_idle_timeout_secs {
        parts.push(format!("gateway_idle_timeout_secs={idle_timeout}"));
    }
    match (diagnostics.remote_host, diagnostics.remote_port) {
        (Some(remote_host), Some(remote_port)) => {
            parts.push(format!("remote={remote_host}:{remote_port}"));
        }
        (Some(remote_host), None) => {
            parts.push(format!("remote_host={remote_host}"));
        }
        (None, Some(remote_port)) => {
            parts.push(format!("remote_port={remote_port}"));
        }
        (None, None) => {}
    }
    if let Some(launch) = diagnostics.launch {
        let args = launch
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join(" ");
        parts.extend([
            format!("spawned_pid={}", launch.pid),
            format!("executable={}", launch.executable.display()),
            format!("args={args}"),
            format!("stdout_log={}", launch.stdout_log.display()),
            format!("stderr_log={}", launch.stderr_log.display()),
            format!("manifest={}", launch.manifest_path.display()),
        ]);
    } else {
        parts.push("spawned_pid=<none>".to_string());
    }
    parts.join("; ")
}

// ── Spawn ──────────────────────────────────────────────────────────────────

/// Keep this process's stdin/stdout/stderr out of the children it spawns.
///
/// A Windows child inherits every inheritable handle of its parent, not only
/// the stdio it is given, so a detached child (gateway, DCC) would hold the
/// caller's output pipes open and a caller that reads to EOF (an agent) waits
/// until that child exits. `Stdio::inherit` still works: it duplicates the
/// handle for the child. No-op elsewhere (Unix fds are close-on-exec).
pub fn keep_std_handles_from_children() {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

        let handles = [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ];
        for handle in handles.into_iter().filter(|handle| !handle.is_null()) {
            // SAFETY: a std handle of this process, or a value the call rejects.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        }
    }
}

/// Spawn a detached gateway process from the given `exe` binary.
///
/// Returns the child process ID. The caller is responsible for resolving the
/// binary path (e.g. via gateway discovery or `current_exe`).
pub fn spawn_detached_gateway(
    exe: &Path,
    args: &[OsString],
    registry_dir: &Path,
) -> anyhow::Result<u32> {
    let artifacts = spawn_detached_gateway_with_context(
        exe,
        args,
        registry_dir,
        GatewayLaunchContext::default(),
    )?;
    Ok(artifacts.pid)
}

/// Spawn a detached gateway and keep stdout/stderr plus a JSON manifest in
/// the registry directory for post-failure debugging.
pub fn spawn_detached_gateway_with_context(
    exe: &Path,
    args: &[OsString],
    registry_dir: &Path,
    context: GatewayLaunchContext,
) -> anyhow::Result<GatewayLaunchArtifacts> {
    spawn_detached_gateway_with_env(exe, args, registry_dir, context, &[])
}

/// Set by `meshy-dcc` on a gateway that a status command starts, telling it
/// to leave its staged update in place (`meshy_dcc_updater::leave_staged`).
pub const LEAVE_STAGED_UPDATE_ENV: &str = "MESHY_DCC_LEAVE_STAGED_UPDATE";

/// The request to leave a staged update is for the one helper it was given
/// to. A process launched by anything that inherited it (a gateway, a DCC
/// host it started) must not see it.
pub fn remove_inherited_staged_update_request(command: &mut Command) {
    command.env_remove(LEAVE_STAGED_UPDATE_ENV);
}

/// The gateway's environment: the launcher's, without a staged-update request
/// it inherited, plus `env`.
fn set_gateway_env(cmd: &mut Command, registry_dir: &Path, env: &[(&str, &str)]) {
    remove_inherited_staged_update_request(cmd);
    cmd.envs(env.iter().copied())
        .env("MESHY_DCC_REGISTRY_DIR", registry_dir);
}

/// Where the autolaunch manifest of the gateway on `port` is written.
#[must_use]
pub fn launch_manifest_path(registry_dir: &Path, port: u16) -> PathBuf {
    registry_dir.join(format!("{}.json", autolaunch_prefix_for_port(Some(port))))
}

/// [`spawn_detached_gateway_with_context`] with extra environment variables
/// for the gateway process only.
pub fn spawn_detached_gateway_with_env(
    exe: &Path,
    args: &[OsString],
    registry_dir: &Path,
    context: GatewayLaunchContext,
    env: &[(&str, &str)],
) -> anyhow::Result<GatewayLaunchArtifacts> {
    let prefix = gateway_autolaunch_prefix(&context);
    let stdout_log = registry_dir.join(format!("{prefix}-stdout.log"));
    let stderr_log = registry_dir.join(format!("{prefix}-stderr.log"));
    let manifest_path = registry_dir.join(format!("{prefix}.json"));
    let mut cmd = Command::new(exe);
    remove_inherited_host_ui_target(&mut cmd);
    set_gateway_env(&mut cmd, registry_dir, env);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(log_stdio_or_null(&stdout_log, "stdout"))
        .stderr(log_stdio_or_null(&stderr_log, "stderr"));

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    keep_std_handles_from_children();

    let child = cmd
        .spawn()
        .with_context(|| format!("spawning gateway from {}", exe.display()))?;
    let artifacts = GatewayLaunchArtifacts {
        pid: child.id(),
        executable: exe.to_path_buf(),
        args: args.to_vec(),
        stdout_log,
        stderr_log,
        manifest_path,
        child: Some(std::sync::Arc::new(std::sync::Mutex::new(child))),
    };
    write_launch_manifest(registry_dir, &context, &artifacts);
    Ok(artifacts)
}

/// Build the command-line arguments for a standalone gateway process.
pub fn gateway_command_args(
    host: &str,
    port: u16,
    name: Option<&str>,
    remote_host: &str,
    remote_port: u16,
    gateway_idle_timeout_secs: u64,
) -> Vec<OsString> {
    let mut cargs = vec![
        OsString::from("gateway"),
        OsString::from("--host"),
        OsString::from(host),
        OsString::from("--port"),
        OsString::from(port.to_string()),
        OsString::from("--remote-host"),
        OsString::from(remote_host),
        OsString::from("--remote-port"),
        OsString::from(remote_port.to_string()),
        OsString::from("--gateway-idle-timeout-secs"),
        OsString::from(gateway_idle_timeout_secs.to_string()),
    ];
    if let Some(name) = name
        && !name.trim().is_empty()
    {
        cargs.push(OsString::from("--name"));
        cargs.push(OsString::from(name));
    }
    cargs
}

fn gateway_autolaunch_prefix(context: &GatewayLaunchContext) -> String {
    autolaunch_prefix_for_port(context.port)
}

fn autolaunch_prefix_for_port(port: Option<u16>) -> String {
    port.map(|port| format!("gateway-autolaunch-{port}"))
        .unwrap_or_else(|| "gateway-autolaunch".to_string())
}

fn log_stdio_or_null(path: &Path, stream_name: &str) -> Stdio {
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => Stdio::from(file),
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                stream = stream_name,
                error = %err,
                "gateway autolaunch stdio log could not be opened; discarding stream"
            );
            Stdio::null()
        }
    }
}

#[derive(Serialize)]
struct GatewayLaunchManifest {
    pid: u32,
    spawned_at_unix: u64,
    executable: String,
    args: Vec<String>,
    registry_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    health_url: Option<String>,
    #[serde(flatten)]
    context: GatewayLaunchContext,
    stdout_log: String,
    stderr_log: String,
}

fn write_launch_manifest(
    registry_dir: &Path,
    context: &GatewayLaunchContext,
    artifacts: &GatewayLaunchArtifacts,
) {
    let args = artifacts
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().to_string())
        .collect();
    let manifest = GatewayLaunchManifest {
        pid: artifacts.pid,
        spawned_at_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        executable: artifacts.executable.display().to_string(),
        args,
        registry_dir: registry_dir.display().to_string(),
        health_url: context.health_url(),
        context: context.clone(),
        stdout_log: artifacts.stdout_log.display().to_string(),
        stderr_log: artifacts.stderr_log.display().to_string(),
    };
    match serde_json::to_vec_pretty(&manifest)
        .map_err(std::io::Error::other)
        .and_then(|bytes| std::fs::write(&artifacts.manifest_path, bytes))
    {
        Ok(()) => {}
        Err(err) => tracing::warn!(
            path = %artifacts.manifest_path.display(),
            error = %err,
            "gateway autolaunch manifest could not be written"
        ),
    }
}

// ── PID file ───────────────────────────────────────────────────────────────

/// Read a PID from a pidfile, returning `None` if the file doesn't exist or
/// can't be parsed.
pub fn read_pid_from_pidfile(pidfile: Option<&Path>) -> Option<u32> {
    let path = pidfile?;
    let raw = std::fs::read_to_string(path).ok()?;
    raw.trim().parse::<u32>().ok()
}

fn pidfile_temp(path: &Path) -> anyhow::Result<tempfile::NamedTempFile> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating pidfile directory {}", dir.display()))?;
    tempfile::Builder::new()
        .make_in(dir, |p| File::create_new(p))
        .map_err(|err| {
            anyhow::anyhow!(
                "cannot create files in {} for PID publication (write access required): {err}",
                dir.display()
            )
        })
}

/// Check before stopping a running gateway or detaching its replacement.
pub fn check_pidfile_directory(path: &Path) -> anyhow::Result<()> {
    pidfile_temp(path).map(drop)
}

/// Write a PID to a pidfile, creating parent directories as needed.
pub fn write_pidfile(path: &Path, pid: u32) -> anyhow::Result<()> {
    use std::io::Write;

    // Use a sibling and std's rename, which can replace an open destination
    // on Windows. Readers see the previous PID or the complete new one.
    let mut tmp = pidfile_temp(path)?;
    writeln!(tmp, "{pid}")
        .and_then(|()| std::fs::rename(tmp.into_temp_path(), path))
        .with_context(|| format!("writing pidfile {}", path.display()))
}

/// Remove the pidfile if it exists.
pub fn remove_pidfile(pidfile: Option<&Path>) {
    if let Some(path) = pidfile {
        let _ = std::fs::remove_file(path);
    }
}

// ── Process utilities (subprocess-based, no foreign deps) ──────────────────

/// Check whether a process with the given PID is still running.
pub fn is_process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        // Use the Windows API directly via FFI to avoid the `tasklist.exe`
        // shell-out and its overhead (process launch, PATH dependency,
        // locale-dependent output parsing).
        //
        // This uses `extern "system"` declarations rather than adding a
        // `windows-sys` dependency — `windows-sys 0.61` is already in the
        // workspace graph (Cargo.lock), but a direct dep adds compile-time
        // and symbol overhead for two functions.  The raw FFI declarations
        // below are stable and minimal.
        unsafe extern "system" {
            fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> isize;
            fn GetExitCodeProcess(hProcess: isize, lpExitCode: *mut u32) -> i32;
            fn CloseHandle(hObject: isize) -> i32;
            fn GetLastError() -> u32;
        }

        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        const ERROR_INVALID_PARAMETER: u32 = 87;

        // SAFETY: All FFI calls are guarded by null/error checks.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle == 0 {
                // Only report "not alive" when the OS confirms the PID
                // doesn't exist.  Other failures (ERROR_ACCESS_DENIED etc.)
                // are treated as alive — we can't prove otherwise, and a
                // false negative here is worse than a false positive.
                return GetLastError() != ERROR_INVALID_PARAMETER;
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut exit_code);
            CloseHandle(handle);
            // STILL_ACTIVE (259) means the process is running.
            ok != 0 && exit_code == STILL_ACTIVE
        }
    }
    #[cfg(unix)]
    {
        // A child that has exited but whose status the parent has not
        // collected yet is a zombie: it keeps its process-table slot, so
        // `kill` succeeds even though the process holds no descriptors and
        // no port. Treat it as gone — see [`process_is_zombie`].
        #[cfg(target_os = "linux")]
        {
            if process_is_zombie(pid) {
                return false;
            }
        }
        // Signal 0 tests for the process without sending anything.
        // SAFETY: libc::kill is a thin wrapper over the POSIX kill(2) syscall.
        i32::try_from(pid).is_ok_and(|pid| unsafe { libc::kill(pid, 0) } == 0)
    }
}

/// True when `pid` has exited but its exit status has not been collected yet.
///
/// Linux keeps a zombie in the process table until its parent waits on it. It
/// holds no file descriptors and no port, but `kill` still succeeds for it —
/// which made [`is_process_alive`] report a terminated gateway holder as
/// running after recovery had already released its port.
///
/// Reading `/proc` is best-effort: when it is unavailable this returns
/// `false`, leaving the signal probe to decide as before.
#[cfg(target_os = "linux")]
fn process_is_zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .as_deref()
        .and_then(proc_stat_state)
        == Some('Z')
}

/// The state field of a `/proc/<pid>/stat` snapshot.
///
/// `comm` is parenthesised and may itself contain spaces and parentheses
/// (`4242 ((my app)) S 1 ...`), so the state is the first field after the
/// last `)`.
#[cfg(any(test, target_os = "linux"))]
fn proc_stat_state(stat: &str) -> Option<char> {
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .next()?
        .chars()
        .next()
}

/// Send a termination signal to the process with the given PID.
pub fn stop_process(pid: u32) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        // Use the Windows API directly to avoid the `taskkill.exe` shell-out.
        unsafe extern "system" {
            fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> isize;
            fn TerminateProcess(hProcess: isize, uExitCode: u32) -> i32;
            fn CloseHandle(hObject: isize) -> i32;
            fn GetLastError() -> u32;
        }

        const PROCESS_TERMINATE: u32 = 0x0001;
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const ERROR_INVALID_PARAMETER: u32 = 87;

        // SAFETY: All FFI calls are guarded by null/error checks.
        unsafe {
            let handle = OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if handle == 0 {
                let err = GetLastError();
                if err == ERROR_INVALID_PARAMETER {
                    // Process does not exist — idempotent, nothing to stop.
                    return Ok(());
                }
                anyhow::bail!("OpenProcess({pid}) failed: os error 0x{err:X} ({err})");
            }
            let result = TerminateProcess(handle, 1);
            CloseHandle(handle);
            if result == 0 {
                anyhow::bail!("TerminateProcess({pid}) failed");
            }
        }
    }
    #[cfg(unix)]
    {
        // PID 0 refers to the process group on Unix — never valid to stop.
        if pid == 0 {
            return Ok(());
        }
        // Use libc::kill() directly instead of shelling out to /bin/kill.
        // SAFETY: libc::kill is a thin wrapper over the POSIX kill(2) syscall.
        let ret = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        if ret != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                // No such process — idempotent, nothing to stop.
                return Ok(());
            }
            anyhow::bail!("kill({pid}, SIGTERM) failed: {err}");
        }
    }
    Ok(())
}

// ── Default registry dir ───────────────────────────────────────────────────

/// Default registry directory used by the CLI, the gateway and the sidecar:
/// `MESHY_DCC_REGISTRY_DIR`, else the user registry (see
/// [`meshy_dcc_paths::default_registry_dir`]).
pub fn default_registry_dir() -> anyhow::Result<PathBuf> {
    Ok(meshy_dcc_paths::default_registry_dir()?)
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use meshy_dcc_test_utils::EnvVarGuard;
    use tempfile::TempDir;

    // ── Clients for this computer ──────────────────────────────────────

    /// A server answering every request with `body`, recording request lines
    /// and any `Proxy-Authorization` sent with them.
    fn answering(body: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let mut record = line.trim_end().to_string();
                let mut header = String::new();
                while reader.read_line(&mut header).unwrap_or(0) > 2 {
                    if let Some((name, value)) = header.split_once(':')
                        && name.eq_ignore_ascii_case("proxy-authorization")
                    {
                        record = format!("{record} with {}", value.trim());
                    }
                    header.clear();
                }
                log.lock().unwrap().push(record);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (addr, seen)
    }

    async fn get_with(vars: &[(&str, &str)], url: &str) -> String {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        let client = with_env_proxies(reqwest::Client::builder(), move |name| {
            vars.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        })
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
        match client.get(url).send().await {
            Ok(response) => response.text().await.unwrap(),
            Err(_) => "unreachable".to_string(),
        }
    }

    #[tokio::test]
    async fn requests_for_this_computer_skip_the_proxy_and_others_keep_it() {
        let (proxy, proxied) = answering("proxy");
        let (direct, _) = answering("direct");
        let proxy = format!("http://{proxy}");
        let here = format!("http://{direct}/v1/readyz");
        let there = "http://gateway.example.invalid/v1/readyz";

        // This computer: straight to the server, whichever variable is set.
        for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY"] {
            assert_eq!(get_with(&[(name, &proxy)], &here).await, "direct", "{name}");
        }
        // Another host: through the proxy, as reqwest's default would.
        assert_eq!(get_with(&[("HTTP_PROXY", &proxy)], there).await, "proxy");
        assert_eq!(get_with(&[("ALL_PROXY", &proxy)], there).await, "proxy");
        // `NO_PROXY` still applies, and a CGI script uses no proxy.
        let listed = [
            ("HTTP_PROXY", proxy.as_str()),
            ("NO_PROXY", "example.invalid"),
        ];
        assert_eq!(get_with(&listed, there).await, "unreachable");
        let cgi = [("HTTP_PROXY", proxy.as_str()), ("REQUEST_METHOD", "GET")];
        assert_eq!(get_with(&cgi, there).await, "unreachable");

        assert_eq!(
            *proxied.lock().unwrap(),
            [
                format!("GET {there} HTTP/1.1"),
                format!("GET {there} HTTP/1.1")
            ]
        );
    }

    /// A scheme's variable naming a proxy reqwest cannot use falls back to
    /// `ALL_PROXY`, as reqwest's default does.
    #[tokio::test]
    async fn an_unusable_proxy_falls_back_to_all_proxy() {
        let (proxy, proxied) = answering("proxy");
        let there = "http://gateway.example.invalid/v1/readyz";
        let all = format!("http://{proxy}");
        for unusable in ["ftp://127.0.0.1:2121", "", "http://"] {
            let vars = [("HTTP_PROXY", unusable), ("ALL_PROXY", all.as_str())];
            assert_eq!(get_with(&vars, there).await, "proxy", "{unusable:?}");
        }
        // Without a scheme, `http://` is meant.
        assert_eq!(get_with(&[("HTTP_PROXY", &proxy)], there).await, "proxy");
        assert_eq!(proxied.lock().unwrap().len(), 4);
    }

    /// Each scheme gets one proxy, so the credentials of `ALL_PROXY` never go
    /// to the proxy of `HTTP_PROXY`; a proxy's own credentials still go to it.
    #[tokio::test]
    async fn a_proxy_gets_only_its_own_credentials() {
        let (proxy, proxied) = answering("proxy");
        let (fallback, fallback_seen) = answering("fallback");
        let there = "http://gateway.example.invalid/v1/readyz";
        let (http, all) = (
            format!("http://{proxy}"),
            format!("http://user:pass@{fallback}"),
        );

        let both = [("HTTP_PROXY", http.as_str()), ("ALL_PROXY", all.as_str())];
        assert_eq!(get_with(&both, there).await, "proxy");
        let own = format!("http://user:pass@{proxy}");
        assert_eq!(get_with(&[("HTTP_PROXY", &own)], there).await, "proxy");

        assert_eq!(
            *proxied.lock().unwrap(),
            [
                format!("GET {there} HTTP/1.1"),
                format!("GET {there} HTTP/1.1 with Basic dXNlcjpwYXNz"),
            ]
        );
        assert!(fallback_seen.lock().unwrap().is_empty());
    }

    // ── PID file tests ─────────────────────────────────────────────────

    #[test]
    fn test_read_pid_from_pidfile_none() {
        assert!(read_pid_from_pidfile(None).is_none());
    }

    #[test]
    fn test_read_pid_from_pidfile_invalid() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("bad.pid");
        std::fs::write(&path, "not-a-number").unwrap();
        assert!(read_pid_from_pidfile(Some(&path)).is_none());
    }

    #[test]
    fn test_read_pid_from_pidfile_valid() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.pid");
        write_pidfile(&path, 12345).unwrap();
        assert_eq!(read_pid_from_pidfile(Some(&path)), Some(12345));
    }

    #[test]
    fn test_read_pid_from_pidfile_with_newline() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.pid");
        std::fs::write(&path, "12345\n").unwrap();
        assert_eq!(read_pid_from_pidfile(Some(&path)), Some(12345));
    }

    #[cfg(unix)]
    #[test]
    fn pidfile_needs_a_writable_directory_even_if_the_file_is_writable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("gateway.pid");
        write_pidfile(&path, 12345).unwrap();
        let original = dir.path().metadata().unwrap().permissions();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        // A privileged runner may still be able to create files here.
        let writable = File::create_new(dir.path().join("probe")).is_ok();
        let result = check_pidfile_directory(&path);
        std::fs::set_permissions(dir.path(), original).unwrap();
        if !writable {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("create files in"), "{error}");
            assert!(error.contains(&dir.path().display().to_string()), "{error}");
        }
        assert_eq!(read_pid_from_pidfile(Some(&path)), Some(12345));
    }

    #[test]
    fn replacing_a_pidfile_leaves_an_open_reader_on_the_old_value() {
        use std::io::Read;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("gateway.pid");
        write_pidfile(&path, 12345).unwrap();
        let mut reader = File::open(&path).unwrap();
        write_pidfile(&path, 987).unwrap();
        assert_eq!(read_pid_from_pidfile(Some(&path)), Some(987));
        let mut old = String::new();
        reader.read_to_string(&mut old).unwrap();
        assert_eq!(old, "12345\n");
    }

    #[test]
    fn test_write_then_read_pidfile() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("gateway.pid");
        write_pidfile(&path, 99999).unwrap();
        assert_eq!(read_pid_from_pidfile(Some(&path)), Some(99999));
        remove_pidfile(Some(&path));
        assert!(read_pid_from_pidfile(Some(&path)).is_none());
    }

    // ── Process tests ──────────────────────────────────────────────────

    #[test]
    fn test_is_process_alive_current() {
        assert!(is_process_alive(std::process::id()));
    }

    /// Minimal containers have no `kill` program.
    #[cfg(unix)]
    #[test]
    fn test_is_process_alive_needs_no_other_program() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::test_is_process_alive_current"])
            .env("PATH", "/nonexistent")
            .status();
        assert!(status.unwrap().success());
    }

    #[test]
    fn test_is_process_alive_invalid() {
        // PIDs are well under 10 million on every OS.
        assert!(!is_process_alive(9_999_999));
    }

    #[test]
    fn test_stop_process_nonexistent_returns_ok() {
        // Stopping a non-existent PID is idempotent — it should succeed
        // silently without error.
        assert!(stop_process(9_999_999).is_ok());
    }

    #[test]
    fn test_stop_process_invalid_pid_returns_ok() {
        // PID 0 is never valid on Windows; should still be idempotent.
        let result = stop_process(0);
        // On Unix, kill(0) targets the process group — but PID 0 from
        // outside the test may fail differently. Accept both Ok and Err
        // here; the contract is that we don't panic and the error is
        // descriptive.
        if let Err(e) = &result {
            let msg = format!("{e:#}");
            assert!(
                msg.contains("0") || msg.contains("kill"),
                "error should mention the PID or the operation: {msg}"
            );
        }
    }

    // ── Launch lock tests ──────────────────────────────────────────────

    #[test]
    fn test_launch_lock_create_and_drop() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.lock");
        {
            let lock = acquire_launch_lock(&path).unwrap();
            assert!(path.exists());
            // Second acquire must fail with AlreadyExists.
            let err = acquire_launch_lock(&path).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
            drop(lock);
        }
        // After drop, lock file should be removed.
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn the_lock_of_a_restart_does_not_go_stale_while_held() {
        let _env = EnvVarGuard::set(ENV_GATEWAY_LAUNCH_LOCK_STALE_SECS, Some("1"));
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("gateway-launch.lock");
        let lock = lock_launches_for_restart(tmp.path()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let err = acquire_launch_lock(&path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        drop(lock);
        assert!(!path.exists());
    }

    /// The system says it in its own language, and other encodings garble that.
    #[tokio::test]
    async fn a_restart_names_a_launch_under_way_in_our_words() {
        let _env = EnvVarGuard::set(ENV_GATEWAY_LAUNCH_LOCK_STALE_SECS, Some("1"));
        let tmp = TempDir::new().unwrap();
        let held = lock_launches_for_restart(tmp.path()).await.unwrap();
        let error = lock_launches_for_restart(tmp.path()).await.unwrap_err();
        drop(held);
        let text = format!("{error:#}");
        assert!(
            text.contains("another start of it has not finished"),
            "{text}"
        );
        assert!(text.contains("gateway-launch.lock"), "{text}");
        assert!(!text.contains("os error"), "{text}");
    }

    #[test]
    fn test_launch_lock_stale_removed_correctly() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("stale.lock");
        {
            let _f = File::create(&path).unwrap();
        }
        // File is brand new, so it should NOT be stale with a 1 s threshold.
        let result = acquire_launch_lock_with_stale(&path, Duration::from_secs(1));
        assert!(result.is_err());
    }

    #[test]
    fn test_launch_lock_stale_reclaim_with_zero_secs() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("stale0.lock");
        let _f = File::create(&path).unwrap();
        drop(_f);
        let lock = acquire_launch_lock_with_stale(&path, Duration::from_secs(0)).unwrap();
        drop(lock);
        assert!(!path.exists());
    }

    // ── Health check tests ─────────────────────────────────────────────

    #[tokio::test]
    async fn test_gateway_health_ok_unreachable() {
        assert!(!gateway_health_ok("127.0.0.1", 19999).await);
    }

    // ── Command args tests ─────────────────────────────────────────────

    #[test]
    fn test_gateway_command_args_minimal() {
        let argv: Vec<String> =
            gateway_command_args("127.0.0.1", 19765, None, "0.0.0.0", 59765, 30)
                .into_iter()
                .map(|s| s.to_string_lossy().to_string())
                .collect();
        assert!(argv[0] == "gateway");
        assert!(argv.contains(&"--port".to_string()));
        assert!(argv.contains(&"19765".to_string()));
    }

    #[test]
    fn test_gateway_command_args_with_name() {
        let argv: Vec<String> = gateway_command_args(
            "127.0.0.1",
            19765,
            Some("test-gateway"),
            "0.0.0.0",
            59765,
            30,
        )
        .into_iter()
        .map(|s| s.to_string_lossy().to_string())
        .collect();
        assert!(argv.contains(&"--name".to_string()));
        assert!(argv.contains(&"test-gateway".to_string()));
    }

    #[test]
    fn test_gateway_command_args_does_not_include_registry_dir_flag() {
        let argv: Vec<String> = gateway_command_args(
            "127.0.0.1",
            19765,
            Some("gateway-for-test"),
            "0.0.0.0",
            59765,
            30,
        )
        .into_iter()
        .map(|s| s.to_string_lossy().to_string())
        .collect();
        assert!(
            !argv.iter().any(|arg| arg == "--registry-dir"),
            "auto-launched gateway should inherit MESHY_DCC_REGISTRY_DIR instead of exposing --registry-dir"
        );
    }

    #[test]
    fn gateway_ready_timeout_message_includes_debug_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("gateway-launch.lock");
        std::fs::write(&lock_path, "busy").unwrap();
        let launch = GatewayLaunchArtifacts {
            pid: 4242,
            executable: PathBuf::from("meshy-dcc-server"),
            args: gateway_command_args(
                "127.0.0.1",
                19765,
                Some("gateway-for-test"),
                "0.0.0.0",
                59765,
                30,
            ),
            stdout_log: dir.path().join("gateway-autolaunch-19765-stdout.log"),
            stderr_log: dir.path().join("gateway-autolaunch-19765-stderr.log"),
            manifest_path: dir.path().join("gateway-autolaunch-19765.json"),
            child: None,
        };

        let msg = gateway_ready_timeout_message(
            "127.0.0.1",
            19765,
            Duration::from_secs(15),
            GatewayReadyDiagnostics {
                registry_dir: Some(dir.path()),
                launch_lock: Some(&lock_path),
                launch: Some(&launch),
                started: Some(Instant::now()),
                gateway_idle_timeout_secs: Some(30),
                remote_host: Some("0.0.0.0"),
                remote_port: Some(59765),
                service: None,
            },
        );

        assert!(msg.contains("http://127.0.0.1:19765/health"));
        assert!(msg.contains("registry_dir="));
        assert!(msg.contains("launch_lock="));
        assert!(msg.contains("launch_lock_exists=true"));
        assert!(msg.contains("gateway_idle_timeout_secs=30"));
        assert!(msg.contains("remote=0.0.0.0:59765"));
        assert!(msg.contains("spawned_pid=4242"));
        assert!(msg.contains("stdout_log="));
        assert!(msg.contains("stderr_log="));
        assert!(msg.contains("manifest="));
    }

    #[tokio::test]
    async fn ready_wait_stops_when_the_launched_gateway_exits() {
        let dir = tempfile::tempdir().unwrap();
        // The test binary prints its help and exits, like a gateway that dies on start.
        let exe = std::env::current_exe().unwrap();
        let context = GatewayLaunchContext::gateway("127.0.0.1", 19765, "0.0.0.0", 59765, 30);
        let launch = spawn_detached_gateway_with_context(
            &exe,
            &[OsString::from("--help")],
            dir.path(),
            context,
        )
        .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        let started = Instant::now();
        let error = wait_gateway_ready_with_diagnostics(
            "127.0.0.1",
            port,
            Duration::from_secs(60),
            GatewayReadyDiagnostics {
                launch: Some(&launch),
                ..GatewayReadyDiagnostics::default()
            },
        )
        .await
        .unwrap_err();

        assert!(started.elapsed() < Duration::from_secs(20), "{error}");
        assert!(
            error.to_string().contains("gateway process exited"),
            "{error}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn gateway_spawn_does_not_inherit_parent_ui_target() {
        const FIXTURE: &str = "MESHY_DCC_TEST_GATEWAY_UI_TARGET_FIXTURE";
        if let Some(root) = std::env::var_os(FIXTURE) {
            let root = PathBuf::from(root);
            let mut script = HOST_UI_TARGET_ENV
                .iter()
                .map(|key| format!("test -z \"${{{key}+x}}\" || exit 91\n"))
                .collect::<String>();
            script.push_str(concat!(
                "printf '%s\\n' \"$MESHY_DCC_REGISTRY_DIR\" \"$MESHY_DCC_DATA_DIR\" ",
                "\"$MESHY_DCC_CATALOG_PATH\" \"$MESHY_DCC_GATEWAY_PORT\" ",
                "\"$MESHY_DCC_CONTEXT_BUNDLE\" \"$MESHY_DCC_PROJECT\" ",
                "\"$MESHY_DCC_PACKAGE_PROVENANCE\" \"$MESHY_DCC_UI_CONTROL_BACKEND\""
            ));
            let artifacts = spawn_detached_gateway_with_context(
                Path::new("/bin/sh"),
                &[OsString::from("-c"), script.into()],
                &root,
                GatewayLaunchContext::default(),
            )
            .unwrap();
            assert!(
                artifacts
                    .child
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .wait()
                    .unwrap()
                    .success()
            );
            let observed = std::fs::read_to_string(artifacts.stdout_log).unwrap();
            assert_eq!(
                observed.lines().collect::<Vec<_>>(),
                [
                    root.to_str().unwrap(),
                    "fixture-data",
                    "fixture-catalog",
                    "19866",
                    "fixture-context",
                    "fixture-workspace",
                    "fixture-origin",
                    "cua"
                ]
            );
            return;
        }
        // Inject stale parent identity in an isolated test process, never the
        // parallel test runner's global environment.
        let root = tempfile::tempdir().unwrap();
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::gateway_spawn_does_not_inherit_parent_ui_target",
            ])
            .env(FIXTURE, root.path())
            .envs(
                HOST_UI_TARGET_ENV
                    .iter()
                    .map(|key| (*key, "stale-parent-target")),
            )
            .env("MESHY_DCC_DATA_DIR", "fixture-data")
            .env("MESHY_DCC_CATALOG_PATH", "fixture-catalog")
            .env("MESHY_DCC_GATEWAY_PORT", "19866")
            .env("MESHY_DCC_CONTEXT_BUNDLE", "fixture-context")
            .env("MESHY_DCC_PROJECT", "fixture-workspace")
            .env("MESHY_DCC_PACKAGE_PROVENANCE", "fixture-origin")
            .env("MESHY_DCC_UI_CONTROL_BACKEND", "cua")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(std::fs::read_dir(root.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with("-stdout.log")
        }));
    }

    #[test]
    fn a_gateway_never_inherits_a_staged_update_request() {
        let dir = tempfile::tempdir().unwrap();
        let request = |env: &[(&str, &str)]| {
            let mut cmd = Command::new("gateway");
            set_gateway_env(&mut cmd, dir.path(), env);
            cmd.get_envs()
                .find(|(name, _)| *name == LEAVE_STAGED_UPDATE_ENV)
                .map(|(_, value)| value.map(std::ffi::OsStr::to_owned))
        };
        // Removed from what the launcher inherited ...
        assert_eq!(request(&[]), Some(None));
        // ... and set only when the launcher passes it on purpose.
        assert_eq!(
            request(&[(LEAVE_STAGED_UPDATE_ENV, "1")]),
            Some(Some("1".into()))
        );
    }

    #[test]
    fn the_manifest_records_a_gateway_that_leaves_its_update() {
        let mut context = GatewayLaunchContext::gateway("127.0.0.1", 19765, "127.0.0.1", 0, 30);
        assert!(serde_json::to_value(&context).unwrap()["leaves_staged_update"].is_null());
        context.leaves_staged_update = Some(true);
        assert_eq!(
            serde_json::to_value(&context).unwrap()["leaves_staged_update"],
            true
        );
        let dir = Path::new("/registry");
        assert_eq!(
            launch_manifest_path(dir, 19765),
            dir.join(format!("{}.json", gateway_autolaunch_prefix(&context)))
        );
    }

    #[test]
    fn spawn_detached_gateway_with_context_writes_debug_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let args = vec![OsString::from("--help")];
        let mut context = GatewayLaunchContext::gateway("127.0.0.1", 19765, "0.0.0.0", 59765, 30);
        context.adapter_dcc = Some("maya".to_string());
        context.adapter_version = Some("0.1.0-test".to_string());
        context.crate_version = Some("0.18.19-test".to_string());

        let artifacts =
            spawn_detached_gateway_with_context(&exe, &args, dir.path(), context).unwrap();

        assert_eq!(artifacts.executable, exe);
        assert_eq!(artifacts.args, args);
        assert!(artifacts.pid > 0);
        assert!(artifacts.stdout_log.exists());
        assert!(artifacts.stderr_log.exists());
        assert!(artifacts.manifest_path.exists());
        assert_eq!(
            artifacts
                .stdout_log
                .file_name()
                .and_then(|name| name.to_str()),
            Some("gateway-autolaunch-19765-stdout.log")
        );
        assert_eq!(
            artifacts
                .stderr_log
                .file_name()
                .and_then(|name| name.to_str()),
            Some("gateway-autolaunch-19765-stderr.log")
        );
        assert_eq!(
            artifacts
                .manifest_path
                .file_name()
                .and_then(|name| name.to_str()),
            Some("gateway-autolaunch-19765.json")
        );

        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&artifacts.manifest_path).unwrap()).unwrap();
        assert_eq!(manifest["pid"].as_u64(), Some(artifacts.pid as u64));
        assert_eq!(
            manifest["executable"].as_str(),
            Some(artifacts.executable.display().to_string().as_str())
        );
        assert_eq!(manifest["args"].as_array().map(Vec::len), Some(1));
        assert_eq!(manifest["args"][0].as_str(), Some("--help"));
        assert_eq!(
            manifest["registry_dir"].as_str(),
            Some(dir.path().display().to_string().as_str())
        );
        assert_eq!(
            manifest["health_url"].as_str(),
            Some("http://127.0.0.1:19765/health")
        );
        assert_eq!(manifest["host"].as_str(), Some("127.0.0.1"));
        assert_eq!(manifest["port"].as_u64(), Some(19765));
        assert_eq!(manifest["remote_host"].as_str(), Some("0.0.0.0"));
        assert_eq!(manifest["remote_port"].as_u64(), Some(59765));
        assert_eq!(manifest["gateway_idle_timeout_secs"].as_u64(), Some(30));
        assert_eq!(manifest["adapter_dcc"].as_str(), Some("maya"));
        assert_eq!(manifest["adapter_version"].as_str(), Some("0.1.0-test"));
        assert_eq!(manifest["crate_version"].as_str(), Some("0.18.19-test"));
        assert_eq!(
            manifest["stdout_log"].as_str(),
            Some(artifacts.stdout_log.display().to_string().as_str())
        );
        assert_eq!(
            manifest["stderr_log"].as_str(),
            Some(artifacts.stderr_log.display().to_string().as_str())
        );
        assert!(
            manifest["spawned_at_unix"]
                .as_u64()
                .is_some_and(|value| value > 0)
        );
    }

    // ── Default registry dir tests ─────────────────────────────────────

    #[test]
    fn test_default_registry_dir_is_the_user_registry_not_the_temp_dir() {
        let data = std::env::temp_dir().join("meshy-dcc-gateway-ensure-data-root");
        let _guard = meshy_dcc_test_utils::EnvVarsGuard::set(&[
            ("MESHY_DCC_REGISTRY_DIR", None),
            ("MESHY_DCC_DATA_DIR", data.to_str()),
        ]);

        let dir = default_registry_dir().unwrap();

        assert_eq!(
            dir,
            data.join("registry"),
            "CLI gateway ensure, sidecar startup, and GatewayRunner must share the same default FileRegistry"
        );
        assert_ne!(dir, meshy_dcc_paths::legacy_registry_dir());
    }

    #[test]
    fn test_default_registry_dir_honours_env_var_override() {
        let custom = std::env::temp_dir().join("meshy-dcc-registry-test");
        let _guard = EnvVarGuard::set("MESHY_DCC_REGISTRY_DIR", custom.to_str());

        let dir = default_registry_dir().unwrap();

        assert_eq!(dir, custom);
    }

    // ── Stale lock reclaim integration tests ───────────────────────────

    #[test]
    fn stale_gateway_launch_lock_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway-launch.lock");
        std::fs::write(&path, "stale").unwrap();

        let lock = acquire_launch_lock_with_stale(&path, Duration::ZERO)
            .expect("stale launch lock should be reclaimed");

        assert!(path.exists());
        drop(lock);
        assert!(!path.exists());
    }

    #[test]
    fn fresh_gateway_launch_lock_stays_single_flight() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway-launch.lock");
        std::fs::write(&path, "busy").unwrap();

        let err = match acquire_launch_lock_with_stale(&path, Duration::from_secs(3600)) {
            Ok(_) => panic!("fresh launch lock should remain busy"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(path.exists());
    }

    #[test]
    fn proc_stat_state_reads_the_field_after_the_command_name() {
        // `comm` is parenthesised and can contain spaces and parentheses, so
        // only the last `)` delimits it.
        assert_eq!(
            proc_stat_state("4242 (meshy-dcc-server) S 1 4242"),
            Some('S')
        );
        assert_eq!(proc_stat_state("4242 ((my app)) Z 1 4242"), Some('Z'));
        assert_eq!(proc_stat_state("4242 (unterminated"), None);
    }

    /// A exited-but-uncollected child is a zombie and must not be reported as
    /// alive: it holds no port and cannot serve anything, so treating it as
    /// running would make the port-recovery path wait forever.
    #[cfg(target_os = "linux")]
    #[test]
    fn zombie_child_is_not_alive() {
        let Ok(mut child) = Command::new("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            eprintln!("skipping: could not spawn `true`");
            return;
        };
        let pid = child.id();

        // Wait for the child to exit without collecting it, which is what
        // leaves it a zombie owned by this process.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .as_deref()
                .and_then(proc_stat_state);
            if state == Some('Z') {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(
            !is_process_alive(pid),
            "a zombie holds no port and must not be reported as alive"
        );
        // Collect it so the test leaves nothing behind.
        let _ = child.wait();
    }
}
