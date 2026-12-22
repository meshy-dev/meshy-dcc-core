use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use meshy_dcc_gateway::{ElectionInfo, has_newer_sentinel, is_newer_election, is_newer_version};
use meshy_dcc_gateway_ensure as ensure;
use meshy_dcc_gateway_ensure::launch_flags::LaunchFlags;
use meshy_dcc_gateway_ensure::registered_service::{
    RegisteredService, default_idle_timeout, start_registered_service,
};
use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::{GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry};
use serde_json::Value;

const GATEWAY_SENTINEL_STALE_SECS: u64 = 30;
const GATEWAY_TAKEOVER_WAIT_SECS: u64 = 20;
const RESIDENT_GATEWAY_PROBE_TIMEOUT_MS: u64 = 800;
/// How long a challenger that got no answer to its yield watches for the
/// resident to stop. A resident of an older version may wait on the registry
/// lock (2 s by default) before it stops accepting.
const LOST_YIELD_WAIT_SECS: u64 = 6;
pub const AUTO_ENSURE_GATEWAY_IDLE_TIMEOUT_SECS: u64 =
    meshy_dcc_gateway::gateway::idle_timeout::AUTO_ENSURE_DEFAULT;

/// Helpers for auto-launching the standalone gateway from inside another
/// process (the per-DCC sidecar / embedded server).
#[derive(Debug, Clone)]
pub struct EnsureGatewayOptions {
    pub host: String,
    pub port: u16,
    pub name: Option<String>,
    pub registry_dir: PathBuf,
    pub remote_host: String,
    pub remote_port: u16,
    /// Crate (meshy-dcc-server) version to advertise for version-aware takeover.
    pub crate_version: Option<String>,
    /// Adapter package version (e.g. meshy_dcc_maya = "0.3.0").
    pub adapter_version: Option<String>,
    /// Adapter DCC type (e.g. "maya", "blender").
    pub adapter_dcc: Option<String>,
    /// Gateway idle timeout after last backend exits (0 = persist mode).
    /// `None`, when nobody chose one, is settled at each launch: the user may
    /// register the background service while this host runs.
    pub gateway_idle_timeout_secs: Option<u64>,
}

impl EnsureGatewayOptions {
    fn idle_timeout_secs(&self) -> u64 {
        self.gateway_idle_timeout_secs.unwrap_or_else(|| {
            default_idle_timeout(&self.host, self.port, AUTO_ENSURE_GATEWAY_IDLE_TIMEOUT_SECS)
        })
    }
}

/// How this process got a gateway started.
enum Launched {
    /// It runs detached from this process.
    Detached(Box<ensure::GatewayLaunchArtifacts>),
    /// The OS runs it as the registered service.
    Service(Box<RegisteredService>),
}

/// Ensure the machine-wide gateway is reachable, launching it once if needed.
///
/// When a gateway is already running, checks whether this sidecar carries a
/// newer crate/adapter version.  If it does, the sidecar writes a sentinel
/// entry into the FileRegistry to trigger the gateway's voluntary yield
/// (the gateway checks `has_newer_sentinel` every 15 s), then waits for
/// the old gateway to exit before spawning a replacement.
pub async fn ensure_gateway_running(opts: &EnsureGatewayOptions) -> anyhow::Result<()> {
    if opts.port == 0 {
        return Ok(());
    }

    if ensure::gateway_health_ok(&opts.host, opts.port).await {
        try_version_takeover(opts).await?;
        return Ok(());
    }

    let started = Instant::now();
    std::fs::create_dir_all(&opts.registry_dir)
        .with_context(|| format!("creating registry dir {}", opts.registry_dir.display()))?;
    let lock_path = opts.registry_dir.join("gateway-launch.lock");
    let mut launch = None;
    match ensure::acquire_launch_lock(&lock_path) {
        Ok(lock) => {
            if ensure::gateway_health_ok(&opts.host, opts.port).await {
                // A takeover launches its replacement under this lock itself.
                drop(lock);
                try_version_takeover(opts).await?;
                return Ok(());
            }
            launch = Some(launch_gateway(opts)?);
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            tracing::info!(
                path = %lock_path.display(),
                "another process is launching the gateway"
            );
        }
        Err(err) => return Err(err).with_context(|| format!("creating {}", lock_path.display())),
    }

    wait_gateway_ready(
        opts,
        &lock_path,
        launch.as_ref(),
        started,
        Duration::from_secs(ensure::resolve_ensure_timeout_secs(0)),
    )
    .await
}

// ── Version takeover ───────────────────────────────────────────────────────

/// When the gateway port is already occupied, check whether we carry a newer
/// version than the running gateway.  If we do, write a sentinel entry with
/// our version info so the gateway's cleanup loop (`has_newer_sentinel`)
/// triggers a voluntary yield, then wait for the port to free up and spawn
/// the replacement.
async fn try_version_takeover(opts: &EnsureGatewayOptions) -> anyhow::Result<()> {
    let Some(crate_version) = opts.crate_version.as_deref() else {
        return Ok(());
    };
    if crate_version.is_empty() {
        return Ok(());
    }

    let _ = std::fs::create_dir_all(&opts.registry_dir);
    let reg = FileRegistry::new(&opts.registry_dir)
        .with_context(|| format!("opening FileRegistry at {}", opts.registry_dir.display()))?;

    let our_info = ElectionInfo::new(
        crate_version,
        opts.adapter_version.as_deref(),
        opts.adapter_dcc.as_deref(),
    );

    // If the running gateway is already newer than us, nothing to do.
    let stale_timeout = Duration::from_secs(GATEWAY_SENTINEL_STALE_SECS);
    if has_newer_sentinel(&reg, our_info, stale_timeout) {
        tracing::info!(
            our_version = crate_version,
            adapter = ?opts.adapter_version,
            "running gateway sentinel is newer; no takeover needed"
        );
        return Ok(());
    }

    // Determine if we are newer than the existing sentinel.
    let sentinels = reg.list_instances(GATEWAY_SENTINEL_DCC_TYPE);
    let should_takeover = sentinels.iter().any(|entry| {
        if entry.is_stale(stale_timeout) {
            return false;
        }
        let Some(their_version) = entry.version.as_deref() else {
            return false;
        };
        let their_info = ElectionInfo::new(
            their_version,
            entry.adapter_version.as_deref(),
            entry.adapter_dcc.as_deref(),
        );
        is_newer_election(our_info, their_info)
    });

    if !should_takeover {
        try_direct_gateway_takeover(opts, crate_version).await?;
        return Ok(());
    }

    tracing::info!(
        crate_version = crate_version,
        adapter_version = ?opts.adapter_version,
        adapter_dcc = ?opts.adapter_dcc,
        "sidecar is newer than current gateway — triggering version takeover"
    );

    // Write a sentinel with our version.  The gateway's 15 s cleanup loop
    // calls `has_newer_sentinel` and will voluntarily yield.
    let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, &opts.host, opts.port);
    sentinel.version = Some(crate_version.to_string());
    sentinel.adapter_version = opts.adapter_version.clone();
    sentinel.adapter_dcc = opts.adapter_dcc.clone();
    reg.register(sentinel)
        .with_context(|| "registering takeover sentinel")?;

    // Wait for the old gateway to yield (up to ~20 s for the 15 s cleanup
    // interval + grace).
    if wait_for_gateway_down(
        &opts.host,
        opts.port,
        Duration::from_secs(GATEWAY_TAKEOVER_WAIT_SECS),
    )
    .await
    {
        tracing::info!("old gateway yielded — spawning new gateway");
        return spawn_gateway_with_lock(opts).await;
    }

    tracing::warn!(
        timeout_secs = GATEWAY_TAKEOVER_WAIT_SECS,
        "old gateway did not yield within timeout; continuing with existing gateway"
    );
    Ok(())
}

async fn try_direct_gateway_takeover(
    opts: &EnsureGatewayOptions,
    crate_version: &str,
) -> anyhow::Result<()> {
    direct_gateway_takeover(opts, crate_version, spawn_gateway_with_lock).await
}

/// [`try_direct_gateway_takeover`] with the replacement launch passed in, so
/// tests can tell whether a replacement is started.
async fn direct_gateway_takeover<'a, F, Fut>(
    opts: &'a EnsureGatewayOptions,
    crate_version: &str,
    spawn_replacement: F,
) -> anyhow::Result<()>
where
    F: FnOnce(&'a EnsureGatewayOptions) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>> + 'a,
{
    let Some(resident_version) = probe_resident_gateway_version(&opts.host, opts.port).await else {
        tracing::debug!(
            host = %opts.host,
            port = opts.port,
            "gateway is healthy but resident version could not be probed; no takeover requested"
        );
        return Ok(());
    };

    if !is_newer_version(crate_version, &resident_version) {
        tracing::debug!(
            our_version = crate_version,
            resident_version = %resident_version,
            "resident gateway is not older; no direct takeover needed"
        );
        return Ok(());
    }

    tracing::info!(
        crate_version = crate_version,
        resident_version = %resident_version,
        adapter_version = ?opts.adapter_version,
        adapter_dcc = ?opts.adapter_dcc,
        "sidecar is newer than resident gateway without a local sentinel; requesting direct yield"
    );

    let wait_secs = match request_gateway_yield(&opts.host, opts.port, crate_version).await {
        YieldAnswer::Accepted => GATEWAY_TAKEOVER_WAIT_SECS,
        YieldAnswer::Refused => {
            tracing::warn!(
                host = %opts.host,
                port = opts.port,
                "resident gateway refused direct yield request; continuing with existing gateway"
            );
            return Ok(());
        }
        YieldAnswer::Unknown => LOST_YIELD_WAIT_SECS,
    };

    // A lost answer may have stopped the resident. A connection refusal tells
    // us the listener closed; a slow health response alone does not.
    if wait_for_port_closed(&opts.host, opts.port, Duration::from_secs(wait_secs)).await {
        tracing::info!("resident gateway yielded — spawning new gateway");
        return spawn_replacement(opts).await;
    }

    anyhow::ensure!(
        ensure::gateway_health_ok(&opts.host, opts.port).await,
        "no healthy gateway at {}:{} after direct yield request",
        opts.host,
        opts.port
    );
    tracing::debug!("a healthy gateway is still serving after the direct yield request");
    Ok(())
}

async fn probe_resident_gateway_version(host: &str, port: u16) -> Option<String> {
    let client = ensure::local_client_builder()
        .timeout(Duration::from_millis(RESIDENT_GATEWAY_PROBE_TIMEOUT_MS))
        .build()
        .ok()?;

    let url = format!("http://{host}:{port}/admin/api/health");
    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body = response.json::<Value>().await.ok()?;
    resident_gateway_version_from_admin_health(&body).map(str::to_string)
}

fn resident_gateway_version_from_admin_health(body: &Value) -> Option<&str> {
    body.get("version")
        .and_then(Value::as_str)
        .or_else(|| {
            body.pointer("/gateway/current/version")
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// What a resident gateway made of a yield request.
#[derive(Debug, PartialEq, Eq)]
enum YieldAnswer {
    Accepted,
    /// The resident rejected the request.
    Refused,
    /// No answer: a timeout or a connection error, after which the resident
    /// may or may not be stepping down.
    Unknown,
}

async fn request_gateway_yield(host: &str, port: u16, crate_version: &str) -> YieldAnswer {
    let client = match ensure::local_client_builder()
        .timeout(Duration::from_secs(2))
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            tracing::warn!(error = %err, "failed to build HTTP client for gateway yield");
            return YieldAnswer::Unknown;
        }
    };

    let url = format!("http://{host}:{port}/gateway/yield");
    let response = match client
        .post(url)
        .json(&serde_json::json!({
            "challenger_version": crate_version,
            "reason": "version_preempt_missing_registry_sentinel"
        }))
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => {
            tracing::debug!(error = %err, "gateway yield request got no answer");
            return YieldAnswer::Unknown;
        }
    };

    if response.status().is_success() {
        YieldAnswer::Accepted
    } else if response.status().is_client_error() {
        YieldAnswer::Refused
    } else {
        YieldAnswer::Unknown
    }
}

/// Whether `host:port` refuses connections within `timeout`. A refusal is the
/// only proof that nothing serves there: a busy resident times out instead.
async fn wait_for_port_closed(host: &str, port: u16, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    // One address string, as the gateway binds and the HTTP probes connect:
    // an IPv6 host comes in brackets, which a separate host does not resolve.
    let addr = format!("{host}:{port}");
    loop {
        // Windows retries a refused loopback connect and reports the refusal
        // after about 2 s, so a shorter attempt would never see it.
        let attempt = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_secs(3));
        let connect = tokio::net::TcpStream::connect(addr.as_str());
        if let Ok(Err(err)) = tokio::time::timeout(attempt, connect).await
            && err.kind() == std::io::ErrorKind::ConnectionRefused
        {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn wait_for_gateway_down(host: &str, port: u16, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if !ensure::gateway_health_ok(host, port).await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    false
}

/// Acquire the launch lock and spawn the gateway, then wait for it to be
/// ready.  Used after a version takeover has freed the port.
async fn spawn_gateway_with_lock(opts: &EnsureGatewayOptions) -> anyhow::Result<()> {
    let started = Instant::now();
    std::fs::create_dir_all(&opts.registry_dir)
        .with_context(|| format!("creating registry dir {}", opts.registry_dir.display()))?;
    let lock_path = opts.registry_dir.join("gateway-launch.lock");
    let mut launch = None;
    match ensure::acquire_launch_lock(&lock_path) {
        Ok(_lock) => {
            if ensure::gateway_health_ok(&opts.host, opts.port).await {
                return Ok(());
            }
            launch = Some(launch_gateway(opts)?);
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            tracing::info!(
                path = %lock_path.display(),
                "another process is launching the gateway"
            );
        }
        Err(err) => return Err(err).with_context(|| format!("creating {}", lock_path.display())),
    }
    wait_gateway_ready(
        opts,
        &lock_path,
        launch.as_ref(),
        started,
        takeover_ready_timeout(),
    )
    .await
}

fn takeover_ready_timeout() -> Duration {
    // A closed listener can still hold the port in TIME_WAIT. Give the
    // replacement daemon time to finish its exclusive-bind retries.
    Duration::from_secs(ensure::resolve_ensure_timeout_secs(
        super::CONTEST_PORT_SECS + ensure::DEFAULT_ENSURE_TIMEOUT_SECS,
    ))
}

async fn wait_gateway_ready(
    opts: &EnsureGatewayOptions,
    lock_path: &Path,
    launch: Option<&Launched>,
    started: Instant,
    timeout: Duration,
) -> anyhow::Result<()> {
    let (launch, service) = match launch {
        Some(Launched::Detached(launch)) => (Some(&**launch), None),
        Some(Launched::Service(service)) => (None, Some(&**service)),
        None => (None, None),
    };
    ensure::wait_gateway_ready_with_diagnostics(
        &opts.host,
        opts.port,
        timeout,
        ensure::GatewayReadyDiagnostics {
            registry_dir: Some(&opts.registry_dir),
            launch_lock: Some(lock_path),
            launch,
            started: Some(started),
            gateway_idle_timeout_secs: Some(opts.idle_timeout_secs()),
            remote_host: Some(&opts.remote_host),
            remote_port: Some(opts.remote_port),
            service,
        },
    )
    .await
}

// ── Spawn helper ───────────────────────────────────────────────────────────

fn launch_gateway(opts: &EnsureGatewayOptions) -> anyhow::Result<Launched> {
    let exe =
        std::env::current_exe().context("resolving current executable for detached gateway")?;
    let idle_timeout_secs = opts.idle_timeout_secs();
    let cmd_args = ensure::gateway_command_args(
        &opts.host,
        opts.port,
        opts.name.as_deref(),
        &opts.remote_host,
        opts.remote_port,
        idle_timeout_secs,
    );
    let mut context = ensure::GatewayLaunchContext::gateway(
        &opts.host,
        opts.port,
        &opts.remote_host,
        opts.remote_port,
        idle_timeout_secs,
    );
    if let Some(service) =
        start_registered_service(&exe, &opts.registry_dir, &context, &LaunchFlags::from_env())
    {
        tracing::info!(port = opts.port, "started the registered gateway service");
        return Ok(Launched::Service(Box::new(service)));
    }
    context.adapter_dcc = opts.adapter_dcc.clone();
    context.adapter_version = opts.adapter_version.clone();
    context.crate_version = opts.crate_version.clone();
    let artifacts =
        ensure::spawn_detached_gateway_with_context(&exe, &cmd_args, &opts.registry_dir, context)?;
    tracing::info!(
        port = opts.port,
        pid = artifacts.pid,
        executable = %artifacts.executable.display(),
        stdout_log = %artifacts.stdout_log.display(),
        stderr_log = %artifacts.stderr_log.display(),
        manifest = %artifacts.manifest_path.display(),
        "spawned standalone gateway process"
    );
    Ok(Launched::Detached(Box::new(artifacts)))
}

// ── Re-exports ─────────────────────────────────────────────────────────────

pub use ensure::gateway_health_ok_with_timeout;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_health_probe_reads_running_gateway_version_without_local_sentinel() {
        let body = serde_json::json!({
            "ok": true,
            "version": "0.18.20",
            "gateway": {
                "current": {
                    "version": "0.18.20",
                    "adapter_version": null,
                    "adapter_dcc": null,
                    "metadata": {
                        "gateway_process_exe": "F:\\meshy-dcc-core-maya-verify\\target\\release\\meshy-dcc-server.exe"
                    }
                }
            }
        });
        let version = resident_gateway_version_from_admin_health(&body)
            .expect("admin health should expose the resident gateway version");

        assert_eq!(version, "0.18.20");
    }

    #[test]
    fn admin_health_probe_uses_current_gateway_version_when_top_level_missing() {
        let body = serde_json::json!({
            "gateway": {
                "current": {
                    "version": "0.18.20",
                    "adapter_version": "0.1.31",
                    "adapter_dcc": "maya"
                }
            }
        });
        let version = resident_gateway_version_from_admin_health(&body)
            .expect("gateway.current.version should be enough for resident probing");

        assert_eq!(version, "0.18.20");
    }

    #[test]
    fn resident_gateway_probe_detects_older_cross_registry_gateway() {
        assert!(is_newer_version("0.19.17", "0.18.20"));
    }

    #[test]
    fn resident_gateway_probe_does_not_preempt_same_gateway_version() {
        assert!(!is_newer_version("0.19.17", "0.19.17"));
    }

    #[tokio::test]
    async fn resident_gateway_probe_reads_admin_health_endpoint() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/admin/api/health",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "ok": true,
                    "version": "0.18.20",
                    "gateway": {
                        "current": {
                            "version": "0.18.20",
                            "adapter_version": null,
                            "adapter_dcc": null
                        }
                    }
                }))
            }),
        );
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });

        let version = probe_resident_gateway_version("127.0.0.1", port)
            .await
            .expect("probe should read admin health");

        assert_eq!(version, "0.18.20");
        let _ = shutdown_tx.send(());
        let _ = server.await;
    }

    /// How a resident gateway of an older version answers a yield.
    #[derive(Clone, Copy)]
    enum ResidentAnswer {
        /// Stops accepting and answers 200 at once.
        Accept,
        /// Answers 409 at once and keeps serving.
        Refuse,
        /// Stops accepting at once, but answers only after the challenger
        /// gave up waiting.
        StopThenAnswerLate,
        /// Keeps serving and answers only after the challenger gave up.
        AnswerLate,
    }

    /// Start a resident gateway on `host` that reports version 0.0.1 and has
    /// no sentinel in the challenger's registry; returns its port.
    async fn spawn_resident(host: &str, answer: ResidentAnswer) -> u16 {
        use axum::Json;
        use axum::http::StatusCode;
        use axum::routing::{get, post};

        let listener = tokio::net::TcpListener::bind(format!("{host}:0"))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let stop_tx = std::sync::Arc::new(stop_tx);
        let app = axum::Router::new()
            .route(
                "/health",
                get(|| async { Json(serde_json::json!({"service": "meshy-dcc-gateway"})) }),
            )
            .route(
                "/admin/api/health",
                get(|| async { Json(serde_json::json!({"version": "0.0.1"})) }),
            )
            .route(
                "/gateway/yield",
                post(move || {
                    let stop_tx = stop_tx.clone();
                    async move {
                        if matches!(
                            answer,
                            ResidentAnswer::Accept | ResidentAnswer::StopThenAnswerLate
                        ) {
                            let _ = stop_tx.send(true);
                        }
                        if matches!(
                            answer,
                            ResidentAnswer::StopThenAnswerLate | ResidentAnswer::AnswerLate
                        ) {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                        }
                        match answer {
                            ResidentAnswer::Accept | ResidentAnswer::StopThenAnswerLate => (
                                StatusCode::OK,
                                Json(serde_json::json!({"ok": true, "handoff": true})),
                            ),
                            ResidentAnswer::Refuse | ResidentAnswer::AnswerLate => {
                                (StatusCode::CONFLICT, Json(serde_json::json!({"ok": false})))
                            }
                        }
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.wait_for(|stopped| *stopped).await;
                })
                .await;
        });
        port
    }

    /// Run a direct takeover of the gateway on `host:port`; returns whether
    /// it started a replacement.
    async fn direct_takeover(host: &str, port: u16) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let opts = EnsureGatewayOptions {
            host: host.to_string(),
            ..takeover_options(port, dir.path())
        };
        let mut spawned = false;
        direct_gateway_takeover(&opts, "999.0.0", |_| async {
            spawned = true;
            Ok(())
        })
        .await
        .unwrap();
        spawned
    }

    fn takeover_options(port: u16, registry_dir: &Path) -> EnsureGatewayOptions {
        EnsureGatewayOptions {
            host: "127.0.0.1".to_string(),
            port,
            name: None,
            registry_dir: registry_dir.to_path_buf(),
            remote_host: "127.0.0.1".to_string(),
            remote_port: 0,
            crate_version: Some("999.0.0".to_string()),
            adapter_version: None,
            adapter_dcc: None,
            gateway_idle_timeout_secs: Some(30),
        }
    }

    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn direct_takeover_leaves_a_healthy_replacement_while_resident_registry_is_locked() {
        use meshy_dcc_gateway::gateway::{AdminPersistConfig, GatewayConfig, GatewayRunner};

        let resident_dir = tempfile::tempdir().unwrap();
        let challenger_dir = tempfile::tempdir().unwrap();
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        drop(socket);

        let gateway_config = |dir: &Path, version: &str| GatewayConfig {
            gateway_port: port,
            registry_dir: Some(dir.to_path_buf()),
            server_version: version.to_string(),
            gateway_persist: true,
            challenger_poll_interval_secs: 1,
            admin_persist: AdminPersistConfig {
                sqlite_path: Some(dir.join("admin.sqlite")),
                ..Default::default()
            },
            ..Default::default()
        };
        let resident = GatewayRunner::new(gateway_config(resident_dir.path(), "0.0.1")).unwrap();
        let mut resident_outcome = resident.run_election().await.unwrap();
        assert!(resident_outcome.is_gateway);
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(resident_dir.path().join("services.lock"))
            .unwrap();
        lock.lock().unwrap();

        let opts = takeover_options(port, challenger_dir.path());
        let replacement =
            GatewayRunner::new(gateway_config(&opts.registry_dir, "999.0.0")).unwrap();
        let mut replacement_outcome = None;
        direct_gateway_takeover(&opts, "999.0.0", |_| async {
            replacement_outcome = Some(replacement.run_election().await.unwrap());
            ensure::wait_gateway_ready(&opts.host, opts.port, takeover_ready_timeout()).await
        })
        .await
        .unwrap();
        assert!(ensure::gateway_health_ok(&opts.host, opts.port).await);
        assert_eq!(
            probe_resident_gateway_version(&opts.host, opts.port)
                .await
                .as_deref(),
            Some("999.0.0")
        );

        lock.unlock().unwrap();
        resident_outcome.wait_stopped().await;
        let mut outcome = replacement_outcome.unwrap();
        if let Some(challenger) = outcome.challenger_abort.take() {
            challenger.abort();
        }
        outcome.stop_gateway().await;
    }

    /// The challenger waits for the resident's port to close on the host it
    /// was given, written as the gateway host is (an IPv6 literal in
    /// brackets), and then starts the replacement.
    #[tokio::test]
    async fn direct_takeover_replaces_a_resident_that_yields() {
        for host in ["127.0.0.1", "[::1]"] {
            if host == "[::1]" && std::net::TcpListener::bind("[::1]:0").is_err() {
                eprintln!("skipping {host}: no IPv6 loopback on this machine");
                continue;
            }
            let port = spawn_resident(host, ResidentAnswer::Accept).await;
            assert!(
                direct_takeover(host, port).await,
                "a resident on {host} that yielded must get a replacement"
            );
        }
    }

    /// The answer to a yield can be lost (a timeout, a dropped connection)
    /// after the resident has started stepping down. The challenger then
    /// finds the resident down and starts the replacement.
    #[tokio::test]
    async fn direct_takeover_replaces_a_resident_whose_yield_answer_is_lost() {
        let port = spawn_resident("127.0.0.1", ResidentAnswer::StopThenAnswerLate).await;
        assert!(
            direct_takeover("127.0.0.1", port).await,
            "a resident that stopped must get a replacement"
        );
    }

    #[tokio::test]
    async fn direct_takeover_keeps_a_resident_that_refuses() {
        let port = spawn_resident("127.0.0.1", ResidentAnswer::Refuse).await;
        assert!(!direct_takeover("127.0.0.1", port).await);
        assert!(ensure::gateway_health_ok("127.0.0.1", port).await);
    }

    /// A lost answer from a resident that is still serving starts nothing:
    /// a second gateway would fight it for the port.
    #[tokio::test]
    async fn direct_takeover_keeps_a_resident_still_serving_after_a_lost_answer() {
        let port = spawn_resident("127.0.0.1", ResidentAnswer::AnswerLate).await;
        assert!(!direct_takeover("127.0.0.1", port).await);
        assert!(ensure::gateway_health_ok("127.0.0.1", port).await);
    }

    #[tokio::test]
    async fn direct_yield_request_sends_challenger_version() {
        use std::sync::{Arc, Mutex};

        let seen = Arc::new(Mutex::new(None::<Value>));
        let seen_for_handler = Arc::clone(&seen);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/gateway/yield",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let seen_for_handler = Arc::clone(&seen_for_handler);
                async move {
                    *seen_for_handler.lock().unwrap() = Some(body);
                    axum::Json(serde_json::json!({"ok": true, "handoff": true}))
                }
            }),
        );
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });

        assert_eq!(
            request_gateway_yield("127.0.0.1", port, "0.19.17").await,
            YieldAnswer::Accepted
        );

        let body = seen
            .lock()
            .unwrap()
            .clone()
            .expect("yield request body should be captured");
        assert_eq!(body["challenger_version"], "0.19.17");
        assert_eq!(body["reason"], "version_preempt_missing_registry_sentinel");
        let _ = shutdown_tx.send(());
        let _ = server.await;
    }

    #[test]
    fn auto_launch_gateway_args_do_not_include_registry_dir_flag() {
        let argv: Vec<String> = ensure::gateway_command_args(
            "127.0.0.1",
            19765,
            Some("gateway-for-test"),
            "0.0.0.0",
            59765,
            30,
        )
        .into_iter()
        .map(|arg| arg.to_string_lossy().to_string())
        .collect();

        assert!(
            !argv.iter().any(|arg| arg == "--registry-dir"),
            "auto-launched gateway should inherit MESHY_DCC_REGISTRY_DIR instead of exposing --registry-dir in the command line"
        );
        assert!(argv.iter().any(|arg| arg == "gateway"));
        assert!(argv.iter().any(|arg| arg == "--name"));
    }

    #[test]
    fn stale_gateway_launch_lock_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway-launch.lock");
        std::fs::write(&path, "stale").unwrap();

        let lock = ensure::acquire_launch_lock_with_stale(&path, Duration::ZERO)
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

        let err = match ensure::acquire_launch_lock_with_stale(&path, Duration::from_secs(3600)) {
            Ok(_) => panic!("fresh launch lock should remain busy"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(path.exists());
    }
}
