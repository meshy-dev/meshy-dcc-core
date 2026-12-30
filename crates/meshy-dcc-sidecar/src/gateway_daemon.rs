//! Machine-wide standalone gateway daemon and auto-launch helper.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::Duration;

use clap::Args;
use meshy_dcc_gateway::{
    AdminPersistConfig, GatewayConfig, GatewayRunner, RelaySourceConfig, STANDALONE_GATEWAY_DCC,
};
use meshy_dcc_gateway_ensure::launch_flags::{self, LAUNCH_FLAGS_METADATA, LaunchFlags};
use meshy_dcc_gateway_ensure::restart_options;
use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::{
    GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry, ServiceStatus,
};

const DAEMONIZED_ENV: &str = "MESHY_DCC__DAEMONIZED";

/// How long a standalone gateway keeps contesting a port that nothing answers
/// on. Longer than TCP TIME_WAIT on any platform (30 s macOS, 60 s Linux),
/// which keeps the port unbindable for a while after the previous gateway
/// stops.
const CONTEST_PORT_SECS: u64 = 75;

/// How often a standby gateway checks whether the port owner has gone.
const STANDBY_POLL_SECS: u64 = 5;

#[cfg(feature = "gateway-auto")]
mod guardian;
#[cfg(feature = "gateway-auto")]
mod launcher;

#[cfg(feature = "gateway-auto")]
pub use guardian::{
    GatewayGuardianHandle, GatewayGuardianSettings, GatewayGuardianStatus, spawn_gateway_guardian,
};
#[cfg(feature = "gateway-auto")]
pub use launcher::{
    AUTO_ENSURE_GATEWAY_IDLE_TIMEOUT_SECS, EnsureGatewayOptions, ensure_gateway_running,
};

/// CLI parser for one relay discovery source.
#[derive(Debug, Clone)]
pub struct RelaySourceArg(pub RelaySourceConfig);

impl FromStr for RelaySourceArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (admin_url, public_base_url) = value.split_once('=').ok_or_else(|| {
            "expected ADMIN_URL=PUBLIC_BASE_URL, for example http://127.0.0.1:9872=http://127.0.0.1:9873"
                .to_string()
        })?;
        let admin_url = admin_url.trim();
        let public_base_url = public_base_url.trim();
        if admin_url.is_empty() || public_base_url.is_empty() {
            return Err("relay source admin and public URLs must be non-empty".into());
        }
        Ok(Self(RelaySourceConfig {
            admin_url: admin_url.to_string(),
            public_base_url: public_base_url.to_string(),
            poll_interval_secs: None,
        }))
    }
}

/// CLI surface for the machine-wide gateway process.
#[derive(Debug, Args, Clone)]
pub struct GatewayArgs {
    /// Gateway host/interface to bind.
    #[arg(long, env = "MESHY_DCC_GATEWAY_HOST", default_value = "127.0.0.1")]
    pub host: String,

    /// Well-known gateway port.
    #[arg(long, env = "MESHY_DCC_GATEWAY_PORT", default_value = "19765")]
    pub port: u16,

    /// Human-readable gateway owner label.
    #[arg(long, env = "MESHY_DCC_GATEWAY_NAME")]
    pub name: Option<String>,

    /// Secondary gateway interface. Use 0.0.0.0 or a LAN IP to opt into LAN access.
    #[arg(
        long,
        env = "MESHY_DCC_GATEWAY_REMOTE_HOST",
        default_value = "127.0.0.1"
    )]
    pub remote_host: String,

    /// Remote/LAN gateway port. 0 disables the remote listener.
    #[arg(long, env = "MESHY_DCC_GATEWAY_REMOTE_PORT", default_value = "0")]
    pub remote_port: u16,

    /// Directory for the shared FileRegistry.
    #[arg(long, env = "MESHY_DCC_REGISTRY_DIR")]
    pub registry_dir: Option<PathBuf>,

    /// Disable the Admin UI.
    // The on/off options are `None` when neither the flag nor the variable is
    // set: a restart passes on what was set, `false` included.
    #[arg(
        long,
        env = "MESHY_DCC_NO_ADMIN",
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub no_admin: Option<bool>,

    /// URL prefix for the Admin UI.
    #[arg(long, env = "MESHY_DCC_ADMIN_PATH", default_value = "/admin")]
    pub admin_path: String,

    /// Seconds without a heartbeat before an instance is considered stale.
    #[arg(long, env = "MESHY_DCC_STALE_TIMEOUT", default_value = "30")]
    pub stale_timeout_secs: u64,

    /// Discover LAN-local Meshy DCC endpoints via mDNS/DNS-SD.
    #[cfg(feature = "mdns")]
    #[arg(
        long,
        env = "MESHY_DCC_DISCOVER_MDNS",
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub discover_mdns: Option<bool>,

    /// Tunnel relay discovery source, as `ADMIN_URL=PUBLIC_BASE_URL`.
    ///
    /// Repeat the flag or use comma-separated `MESHY_DCC_RELAY_SOURCES` values.
    #[arg(
        long = "relay-source",
        env = "MESHY_DCC_RELAY_SOURCES",
        value_delimiter = ',',
        value_name = "ADMIN_URL=PUBLIC_BASE_URL"
    )]
    pub relay_sources: Vec<RelaySourceArg>,

    /// Keep the gateway daemon alive even when no backends remain.
    /// Default: false. Use for studio/headless deployments.
    #[arg(
        long,
        env = "MESHY_DCC_GATEWAY_PERSIST",
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub gateway_persist: Option<bool>,

    /// Wait instead of exiting when another gateway already serves the port,
    /// and take the port over once it is free. The macOS login service runs
    /// with this, so the background gateway takes over when a DCC app that
    /// hosted the gateway closes.
    #[arg(long, default_value = "false")]
    pub standby: bool,

    /// Seconds to wait after the last backend exits before shutting down
    /// the gateway daemon. `0` disables idle timeout (same as `--gateway-persist`).
    /// Default: 30 seconds.
    // No clap default: `None` means neither the flag nor the variable is set,
    // so a restart forwards an explicit value even when it equals the default.
    #[arg(long, env = "MESHY_DCC_GATEWAY_IDLE_TIMEOUT_SECS")]
    pub gateway_idle_timeout_secs: Option<u64>,

    /// Enable semantic search (requires `meshy-dcc-core[semantic]` ONNX
    /// runtime). When enabled, `mode=hybrid` combines fuzzy matching with
    /// embedding similarity. Default: false.
    #[arg(
        long,
        env = "MESHY_DCC_SEMANTIC_SEARCH_ENABLED",
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub semantic_search_enabled: Option<bool>,

    /// Detach from the terminal and run as a background daemon.
    /// On Unix this respawns a fresh child in a new session; on Windows
    /// the process respawns itself with DETACHED_PROCESS and
    /// CREATE_NEW_PROCESS_GROUP flags.
    #[arg(
        long,
        env = "MESHY_DCC_DAEMON",
        default_value = "false",
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub daemon: bool,

    /// Write the daemon process ID to this file. Implicitly enables
    /// --daemon when a path is provided.
    #[arg(long, env = "MESHY_DCC_PIDFILE", value_name = "PATH")]
    pub pidfile: Option<PathBuf>,

    /// Restart the running gateway daemon (requires --daemon and --pidfile).
    /// Gracefully stops the old process, then starts a new one.
    /// Prints the new PID, crate version, and log directory on success.
    #[arg(long, default_value = "false")]
    pub restart: bool,
}

impl GatewayArgs {
    /// The idle timeout the gateway runs with.
    pub fn gateway_idle_timeout_secs(&self) -> u64 {
        self.gateway_idle_timeout_secs
            .unwrap_or(meshy_dcc_gateway::gateway::idle_timeout::SERVER_DEFAULT)
    }

    /// The on/off options that were set, for the next gateway of a restart.
    fn launch_flags(&self) -> LaunchFlags {
        LaunchFlags::new([
            (launch_flags::NO_ADMIN, self.no_admin),
            #[cfg(feature = "mdns")]
            (launch_flags::DISCOVER_MDNS, self.discover_mdns),
            (launch_flags::GATEWAY_PERSIST, self.gateway_persist),
            (launch_flags::SEMANTIC_SEARCH, self.semantic_search_enabled),
        ])
    }

    /// Set the options in `flags` that are not set.
    fn fill(&mut self, flags: &LaunchFlags) {
        let fill = |option: &mut Option<bool>, flag| *option = option.or(flags.get(flag));
        fill(&mut self.no_admin, launch_flags::NO_ADMIN);
        #[cfg(feature = "mdns")]
        fill(&mut self.discover_mdns, launch_flags::DISCOVER_MDNS);
        fill(&mut self.gateway_persist, launch_flags::GATEWAY_PERSIST);
        fill(
            &mut self.semantic_search_enabled,
            launch_flags::SEMANTIC_SEARCH,
        );
    }
}

/// Restart the gateway daemon by gracefully stopping the old process
/// and spawning a new one.
///
/// Behaviour matches `multica daemon restart`:
/// 1. Read the PID from `--pidfile`.
/// 2. If a live process owns that PID, send `taskkill /PID <pid> /F`
///    (Windows) or `kill <pid>` (Unix) and wait for it to exit.
/// 3. Spawn a detached replacement gateway (the new process daemonizes
///    itself via `MESHY_DCC__DAEMONIZED=1`).
/// 4. Poll `/health` until the new gateway responds.
/// 5. Print the new PID, crate version, and log directory path.
///
/// Returns an error if no live process is found (use `gateway --daemon`
/// to start fresh).
pub async fn restart_gateway(args: &GatewayArgs) -> anyhow::Result<()> {
    let pidfile = args
        .pidfile
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--restart requires --pidfile <PATH>"))?;

    // Before reading the PID: another restart may be replacing that gateway.
    let _lock = meshy_dcc_gateway_ensure::lock_launches_for_restart(&registry_dir(args)?).await?;

    // ── 1. Read old PID ──────────────────────────────────────────────
    let old_pid = match meshy_dcc_gateway_ensure::read_pid_from_pidfile(Some(pidfile)) {
        Some(pid) => pid,
        None => {
            return Err(anyhow::anyhow!(
                "no live gateway found (pidfile '{}' missing or empty) — use --daemon to start a fresh gateway",
                pidfile.display()
            ));
        }
    };

    meshy_dcc_gateway_ensure::check_pidfile_directory(pidfile)?;

    // ── 2. Check liveness and stop old process ─────────────────────
    if !meshy_dcc_gateway_ensure::is_process_alive(old_pid) {
        // Stale pidfile — clean up and spawn fresh.
        eprintln!(
            "WARN: pidfile '{}' points to a dead process (PID {}); removing stale pidfile",
            pidfile.display(),
            old_pid
        );
        let _ = std::fs::remove_file(pidfile);
        // Fall through to fresh start.
        return restart_spawn_new(args, args.launch_flags()).await;
    }

    meshy_dcc_gateway_ensure::open_apps::check(Some(old_pid))?;

    // What this restart sets, then what the old gateway was started with.
    // Read before it stops and its registry row goes.
    let flags = args.launch_flags().or(recorded_launch_flags(args, old_pid));

    // For the next gateway, should this process be killed before it is up.
    let registry = registry_dir(args)?;
    restart_options::keep(&registry, args.port, &flags);

    eprintln!("Stopping gateway daemon (pid {old_pid})...");
    meshy_dcc_gateway_ensure::stop_process(old_pid)
        .inspect_err(|_| restart_options::forget(&registry, args.port))
        .map_err(|e| anyhow::anyhow!("failed to stop old gateway (pid {old_pid}): {e}"))?;

    // Wait for the old process to exit (poll every 150 ms, up to 15 s).
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        if !meshy_dcc_gateway_ensure::is_process_alive(old_pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    if meshy_dcc_gateway_ensure::is_process_alive(old_pid) {
        eprintln!("WARN: old gateway (pid {old_pid}) did not exit within 15 s; proceeding anyway");
    }

    // ── 3. Spawn new detached gateway ───────────────────────────────
    restart_spawn_new(args, flags).await
}

fn registry_dir(args: &GatewayArgs) -> anyhow::Result<PathBuf> {
    match &args.registry_dir {
        Some(dir) => Ok(dir.clone()),
        None => meshy_dcc_gateway_ensure::default_registry_dir(),
    }
}

/// The registry row of the gateway `pid`.
fn gateway_row(args: &GatewayArgs, pid: u32) -> Option<ServiceEntry> {
    let snapshot = FileRegistry::read_snapshot(&registry_dir(args).ok()?).ok()?;
    snapshot
        .live
        .into_iter()
        .filter(|entry| entry.dcc_type == GATEWAY_SENTINEL_DCC_TYPE)
        .find(|entry| entry.metadata.get("gateway_process_pid") == Some(&pid.to_string()))
}

/// The on/off options the gateway `pid` recorded in its registry row.
fn recorded_launch_flags(args: &GatewayArgs, pid: u32) -> LaunchFlags {
    gateway_row(args, pid)
        .and_then(|entry| {
            Some(LaunchFlags::parse(
                entry.metadata.get(LAUNCH_FLAGS_METADATA)?,
            ))
        })
        .unwrap_or_default()
}

/// The command line of the gateway that replaces the one `args` restarts.
fn replacement_args(args: &GatewayArgs, flags: &LaunchFlags) -> Vec<std::ffi::OsString> {
    // Build the CLI args for the child: `gateway --host ... --daemon --pidfile ...`
    // The child will daemonize itself (MESHY_DCC__DAEMONIZED=1).
    let mut child_args: Vec<std::ffi::OsString> = Vec::new();
    child_args.push(std::ffi::OsString::from("gateway"));
    push_arg(&mut child_args, "--host", &args.host);
    push_arg(&mut child_args, "--port", &args.port.to_string());
    if let Some(ref name) = args.name {
        child_args.push(std::ffi::OsString::from("--name"));
        child_args.push(std::ffi::OsString::from(name));
    }
    push_arg(&mut child_args, "--remote-host", &args.remote_host);
    push_arg(
        &mut child_args,
        "--remote-port",
        &args.remote_port.to_string(),
    );
    push_arg(
        &mut child_args,
        "--stale-timeout-secs",
        &args.stale_timeout_secs.to_string(),
    );
    child_args.extend(flags.args());
    if args.admin_path != "/admin" {
        child_args.push(std::ffi::OsString::from("--admin-path"));
        child_args.push(std::ffi::OsString::from(&args.admin_path));
    }
    if let Some(ref dir) = args.registry_dir {
        child_args.push(std::ffi::OsString::from("--registry-dir"));
        child_args.push(std::ffi::OsString::from(dir.as_os_str()));
    }
    if args.standby {
        child_args.push(std::ffi::OsString::from("--standby"));
    }
    if let Some(idle_timeout) = args.gateway_idle_timeout_secs {
        push_arg(
            &mut child_args,
            "--gateway-idle-timeout-secs",
            &idle_timeout.to_string(),
        );
    }
    child_args.push(std::ffi::OsString::from("--daemon"));
    if let Some(ref pidfile) = args.pidfile {
        child_args.push(std::ffi::OsString::from("--pidfile"));
        child_args.push(std::ffi::OsString::from(pidfile.as_os_str()));
    }
    for rs in &args.relay_sources {
        child_args.push(std::ffi::OsString::from("--relay-source"));
        child_args.push(std::ffi::OsString::from(format!(
            "{}={}",
            rs.0.admin_url, rs.0.public_base_url
        )));
    }
    child_args
}

/// Spawn the new detached gateway process and wait for it to become ready.
async fn restart_spawn_new(args: &GatewayArgs, flags: LaunchFlags) -> anyhow::Result<()> {
    let exe = meshy_dcc_gateway_ensure::current_exe()
        .map_err(|e| anyhow::anyhow!("cannot resolve current executable: {e}"))?;
    let child_args = replacement_args(args, &flags);

    let mut cmd = Command::new(&exe);
    // Detach once so the child handle identifies the actual replacement.
    // A second respawn would leave us relying on the pidfile alone.
    cmd.args(&child_args)
        .env(DAEMONIZED_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_detached_command(&mut cmd);

    let child_pid = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to spawn gateway child: {e}"))?
        .id();

    // ── 4. Wait for new gateway to become ready ────────────────────
    let timeout = Duration::from_secs(meshy_dcc_gateway_ensure::resolve_ensure_timeout_secs(0));
    let deadline = tokio::time::Instant::now() + timeout;
    meshy_dcc_gateway_ensure::wait_gateway_ready(&args.host, args.port, timeout)
        .await
        .map_err(|e| anyhow::anyhow!("gateway did not become ready: {e}"))?;

    let new_pid = verify_replacement(
        args,
        child_pid,
        deadline,
        meshy_dcc_gateway_ensure::listener_pids_on_port,
    )
    .await?;

    let version = env!("CARGO_PKG_VERSION");
    let log_dir = registry_dir(args)?;

    eprintln!("Gateway daemon started (pid {new_pid}, version {version})");
    eprintln!("Logs: {}", log_dir.display());

    Ok(())
}

/// Health only proves that *a* gateway answered. The replacement may still
/// be publishing its PID or may have already lost the port and removed it.
async fn verify_replacement(
    args: &GatewayArgs,
    expected_pid: u32,
    deadline: tokio::time::Instant,
    listeners: impl FnOnce(u16) -> Vec<u32>,
) -> anyhow::Result<u32> {
    use tokio::time::Instant;

    let until = deadline.min(Instant::now() + Duration::from_millis(500));
    let published = loop {
        if meshy_dcc_gateway_ensure::read_pid_from_pidfile(args.pidfile.as_deref())
            == Some(expected_pid)
        {
            break true;
        }
        let now = Instant::now();
        if now >= until {
            break false;
        }
        tokio::time::sleep_until(until.min(now + Duration::from_millis(25))).await;
    };

    // A challenger can have a live registry row without serving the port.
    if published
        && gateway_row(args, expected_pid).is_some_and(|entry| {
            entry.port == args.port
                && entry.metadata.get("gateway_role").map(String::as_str) == Some("active")
        })
    {
        return Ok(expected_pid);
    }
    let owners = listeners(args.port);
    let who = match owners.as_slice() {
        [pid] if *pid == expected_pid => return Ok(expected_pid),
        [pid] => format!(" (process {pid})"),
        [] if !published => anyhow::bail!("could not read new PID from pidfile"),
        _ => String::new(),
    };
    anyhow::bail!(
        "the gateway stopped, but another one that this command did not start now answers on \
         port {}{who}; run `meshy-dcc doctor` to see which program it is, quit that program and \
         start the gateway again",
        args.port
    )
}

/// Push a `--flag` and its value.
fn push_arg(args: &mut Vec<std::ffi::OsString>, flag: &str, value: &str) {
    args.push(std::ffi::OsString::from(flag));
    args.push(std::ffi::OsString::from(value));
}

/// Build the [`GatewayConfig`] that the standalone daemon uses.
///
/// Extracted so the regression test can construct the exact same
/// runtime configuration without invoking the blocking `run` loop.
pub fn build_gateway_config(args: &GatewayArgs, gateway_name: &str) -> GatewayConfig {
    let admin_retention = std::env::var("MESHY_DCC_GATEWAY_ADMIN_RETENTION_DAYS")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(30)
        .clamp(1, 3650);
    GatewayConfig {
        host: args.host.clone(),
        gateway_port: args.port,
        remote_host: Some(args.remote_host.clone()),
        remote_gateway_port: args.remote_port,
        stale_timeout_secs: args.stale_timeout_secs,
        server_name: "meshy-dcc-gateway".to_string(),
        gateway_name: Some(gateway_name.to_string()),
        server_version: env!("CARGO_PKG_VERSION").to_string(),
        registry_dir: args.registry_dir.clone(),
        adapter_dcc: Some(STANDALONE_GATEWAY_DCC.to_string()),
        #[cfg(feature = "mdns")]
        discover_mdns: args.discover_mdns.unwrap_or(false),
        relay_sources: args
            .relay_sources
            .iter()
            .map(|source| source.0.clone())
            .collect(),
        admin_enabled: !args.no_admin.unwrap_or(false),
        admin_path: args.admin_path.clone(),
        admin_persist: AdminPersistConfig {
            sqlite_path: std::env::var_os("MESHY_DCC_GATEWAY_ADMIN_DB").map(PathBuf::from),
            sqlite_retention_days: admin_retention,
            ..AdminPersistConfig::default()
        },
        // The variables are read by the parser, where a flag overrides them.
        // Without an idle timeout the gateway stays up too, and a restart of
        // the background service may ask for it only this way.
        gateway_persist: args
            .gateway_persist
            .unwrap_or(args.gateway_idle_timeout_secs() == 0),
        gateway_idle_timeout_secs: args.gateway_idle_timeout_secs(),
        launch_flags: args.launch_flags(),
        semantic_search_enabled: args.semantic_search_enabled.unwrap_or(false),
        ..GatewayConfig::default()
    }
}

/// Run the standalone gateway until a shutdown signal arrives (or the
/// idle-timeout fires when no backends remain).
pub async fn run(mut args: GatewayArgs) -> anyhow::Result<()> {
    // ── Daemonize if requested ────────────────────────────────────────────
    let _pidfile = if args.daemon || args.pidfile.is_some() {
        daemonize_gateway(&args)?
    } else {
        None
    };

    // A restart that was killed left the options of the gateway it stopped.
    let registry = registry_dir(&args)?;
    args.fill(&restart_options::kept(&registry, args.port));

    let gateway_name = args.name.clone().unwrap_or_else(default_gateway_name);
    let cfg = build_gateway_config(&args, &gateway_name);
    let runner =
        GatewayRunner::new(cfg).map_err(|err| anyhow::anyhow!("creating GatewayRunner: {err}"))?;
    // A standby process logs its own line below when another gateway holds
    // the port, once, instead of one line per check.
    let election = if args.standby {
        runner.run_election_quietly().await
    } else {
        runner.run_election().await
    };
    let mut outcome = election.map_err(|err| anyhow::anyhow!("running gateway election: {err}"))?;

    // Standby: another gateway (for example one a DCC app hosts) serves the
    // port. Exiting cleanly here would leave launchd's KeepAlive with nothing
    // to restart, so no gateway would run once that app closes. Check again
    // every few seconds and take the port when it is free; the OS lets only
    // one process bind it.
    if args.standby && !outcome.is_gateway && outcome.challenger_abort.is_none() {
        tracing::info!(
            host = %args.host,
            port = args.port,
            "another gateway serves the port; standing by until it stops"
        );
        let shutdown = crate::select_shutdown_signal();
        tokio::pin!(shutdown);
        while !outcome.is_gateway && outcome.challenger_abort.is_none() {
            let election = async {
                tokio::time::sleep(Duration::from_secs(STANDBY_POLL_SECS)).await;
                runner.run_election_quietly().await
            };
            tokio::select! {
                sig = &mut shutdown => {
                    tracing::info!(
                        shutdown_reason = sig.unwrap_or("signal"),
                        "standby gateway stopping"
                    );
                    return Ok(());
                }
                result = election => {
                    outcome = result
                        .map_err(|err| anyhow::anyhow!("running gateway election: {err}"))?;
                }
            }
        }
    }

    // A challenger means the port could not be bound although no healthy
    // gateway answers on it, e.g. right after the previous gateway stopped.
    // A host process leaves its challenger to take the port later; this
    // process has nothing else to do, so it contests the port until it wins
    // or a healthy gateway answers there.
    let contest_until = std::time::Instant::now() + Duration::from_secs(CONTEST_PORT_SECS);
    while !outcome.is_gateway && std::time::Instant::now() < contest_until {
        let Some(challenger) = outcome.challenger_abort.take() else {
            break;
        };
        challenger.abort();
        tokio::time::sleep(Duration::from_secs(1)).await;
        outcome = runner
            .run_election()
            .await
            .map_err(|err| anyhow::anyhow!("running gateway election: {err}"))?;
    }

    if !outcome.is_gateway {
        if outcome.challenger_abort.is_some() {
            anyhow::bail!(
                "could not bind {}:{} within {CONTEST_PORT_SECS} s and no healthy gateway answers there",
                args.host,
                args.port
            );
        }
        tracing::info!(
            host = %args.host,
            port = args.port,
            "standalone gateway found an existing owner; exiting"
        );
        return Ok(());
    }

    restart_options::forget(&registry, args.port);

    let gateway_persist = args.gateway_persist.unwrap_or(false);
    let gateway_idle_timeout_secs = args.gateway_idle_timeout_secs();

    tracing::info!(
        gateway_name = %gateway_name,
        host = %args.host,
        port = args.port,
        gateway_persist,
        gateway_idle_timeout_secs,
        "standalone gateway running"
    );

    // ── Wait for shutdown trigger ──────────────────────────────────────────
    let shutdown_reason = tokio::select! {
        sig = crate::select_shutdown_signal() => {
            sig.unwrap_or("signal")
        }
        _ = wait_for_supervisor(&mut outcome) => {
            "gateway_supervisor_exit"
        }
    };
    tracing::info!(shutdown_reason, "standalone gateway shutting down");

    // A second signal cuts the drain short.
    tokio::select! {
        () = stop_gateway(&runner, &mut outcome) => {}
        _ = crate::select_shutdown_signal() => {
            tracing::warn!("second shutdown signal: not waiting for calls in flight");
            if let Some(abort) = outcome.gateway_abort.take() {
                abort.abort();
            }
            if let Some(key) = outcome.sentinel_key.take() {
                let _ = runner.registry.deregister_async(key).await;
            }
        }
    }

    // Drop the pidfile guard so the file is cleaned up.
    drop(_pidfile);
    Ok(())
}

/// Resolve when the gateway supervisor ends on its own (idle timeout, a
/// yield to a newer gateway), leaving `gateway_supervisor` empty.
async fn wait_for_supervisor(outcome: &mut meshy_dcc_gateway::ElectionOutcome) {
    let Some(supervisor) = outcome.gateway_supervisor.as_mut() else {
        return std::future::pending().await;
    };
    let _ = supervisor.await;
    outcome.gateway_supervisor = None;
}

/// Stop the gateway role, letting calls in flight finish, and remove its
/// sentinel. While the calls finish, the sentinel says the gateway is
/// shutting down.
async fn stop_gateway(runner: &GatewayRunner, outcome: &mut meshy_dcc_gateway::ElectionOutcome) {
    // Stop accepting before any registry write, which can wait on the
    // registry lock; mark the sentinel while the calls finish.
    outcome.signal_stop();
    let sentinel_key = outcome.sentinel_key.clone();
    let mark_shutting_down = async {
        if let Some(key) = sentinel_key {
            let _ = runner
                .registry
                .update_status_async(key, ServiceStatus::ShuttingDown)
                .await;
        }
    };
    tokio::join!(mark_shutting_down, outcome.wait_stopped());
    if let Some(key) = outcome.sentinel_key.take() {
        let _ = runner.registry.deregister_async(key).await;
    }
}

/// Daemonize the gateway process and return a pidfile guard for the child.
fn daemonize_gateway(args: &GatewayArgs) -> anyhow::Result<Option<PidfileGuard>> {
    if matches!(std::env::var(DAEMONIZED_ENV).as_deref(), Ok("1")) {
        configure_daemon_child()?;
        let guard = write_gateway_pidfile(&args.pidfile)?;
        if args.daemon && args.pidfile.is_none() {
            tracing::info!(pid = std::process::id(), "gateway running detached");
        }
        return Ok(guard);
    }

    if let Some(path) = &args.pidfile {
        meshy_dcc_gateway_ensure::check_pidfile_directory(path)?;
    }
    let exe = meshy_dcc_gateway_ensure::current_exe().map_err(|err| {
        anyhow::anyhow!("cannot resolve current executable for detached respawn: {err}")
    })?;
    let mut cmd = Command::new(exe);
    cmd.args(std::env::args().skip(1));
    cmd.env(DAEMONIZED_ENV, "1");
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    configure_detached_command(&mut cmd);

    let child = cmd
        .spawn()
        .map_err(|err| anyhow::anyhow!("failed to respawn detached gateway: {err}"))?;

    // Write pidfile for the spawned child before the parent exits.
    if let Some(ref pidfile) = args.pidfile {
        meshy_dcc_gateway_ensure::write_pidfile(pidfile, child.id())?;
    }
    if args.daemon && args.pidfile.is_none() {
        tracing::info!(pid = child.id(), "gateway daemonized (detached child)");
    }
    std::process::exit(0);
}

#[cfg(unix)]
fn configure_daemon_child() -> anyhow::Result<()> {
    let session_id = unsafe { libc::setsid() };
    if session_id < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EPERM) {
            return Err(err).map_err(|err| anyhow::anyhow!("setsid failed in daemon child: {err}"));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn configure_daemon_child() -> anyhow::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn configure_detached_command(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;

    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
fn configure_detached_command(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    meshy_dcc_gateway_ensure::keep_std_handles_from_children();
}

#[cfg(not(any(unix, windows)))]
fn configure_detached_command(_cmd: &mut Command) {}

/// ```ignore
/// A sentinel that removes the pidfile on Drop.
/// ```
struct PidfileGuard {
    path: PathBuf,
}

impl Drop for PidfileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn write_gateway_pidfile(pidfile: &Option<PathBuf>) -> anyhow::Result<Option<PidfileGuard>> {
    let Some(path) = pidfile.as_ref() else {
        return Ok(None);
    };
    meshy_dcc_gateway_ensure::write_pidfile(path, std::process::id())?;
    Ok(Some(PidfileGuard { path: path.clone() }))
}

fn default_gateway_name() -> String {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "local".to_string());
    format!("gateway-{host}-pid{}", std::process::id())
}

#[cfg(test)]
mod tests {
    mod restart;

    use super::*;
    use meshy_dcc_transport::discovery::file_registry::FileRegistry;
    use meshy_dcc_transport::discovery::types::{
        GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry, ServiceStatus,
    };
    use serde_json::json;

    #[test]
    fn bool_flags_accept_boolish_values() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: GatewayArgs,
        }
        use clap::Parser;
        let cli = Cli::try_parse_from(["gw", "--gateway-persist=1", "--daemon=no", "--no-admin"])
            .expect("boolish flag values must parse");
        assert_eq!(cli.args.gateway_persist, Some(true));
        assert!(!cli.args.daemon);
        assert_eq!(cli.args.no_admin, Some(true));
    }

    /// The replacement gets what was set, `false` included, and what the old
    /// gateway recorded; an option nobody set is left to its default.
    #[test]
    fn a_restart_passes_on_the_options_that_were_set() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: GatewayArgs,
        }
        let cli = Cli::try_parse_from(["gw", "--gateway-persist=false"]).unwrap();
        let recorded = LaunchFlags::parse("--no-admin --gateway-persist");
        let args = replacement_args(&cli.args, &cli.args.launch_flags().or(recorded));
        assert!(args.contains(&"--no-admin".into()), "{args:?}");
        assert!(args.contains(&"--gateway-persist=false".into()), "{args:?}");
        assert!(!args.contains(&"--gateway-persist".into()), "{args:?}");
        assert!(
            !args
                .iter()
                .any(|arg| arg.to_string_lossy().contains("semantic")),
            "{args:?}"
        );
    }

    /// An explicit idle timeout equal to the default stays explicit, so a
    /// restart passes it on instead of letting the variable decide.
    #[test]
    fn idle_timeout_records_whether_it_was_given() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: GatewayArgs,
        }
        use clap::Parser;
        if std::env::var_os("MESHY_DCC_GATEWAY_IDLE_TIMEOUT_SECS").is_some() {
            return;
        }
        let implicit = Cli::try_parse_from(["gw"]).unwrap().args;
        assert_eq!(implicit.gateway_idle_timeout_secs, None);
        assert_eq!(implicit.gateway_idle_timeout_secs(), 30);
        assert_eq!(
            build_gateway_config(&implicit, "idle").gateway_idle_timeout_secs,
            30
        );

        let explicit = Cli::try_parse_from(["gw", "--gateway-idle-timeout-secs", "30"])
            .unwrap()
            .args;
        assert_eq!(explicit.gateway_idle_timeout_secs, Some(30));
    }

    #[test]
    fn relay_source_arg_maps_into_gateway_config() {
        let source: RelaySourceArg = "http://127.0.0.1:9872=http://127.0.0.1:9873"
            .parse()
            .expect("relay source arg should parse");

        assert_eq!(source.0.admin_url, "http://127.0.0.1:9872");
        assert_eq!(source.0.public_base_url, "http://127.0.0.1:9873");
        assert!(source.0.poll_interval_secs.is_none());
        assert!(
            "http://127.0.0.1:9872=".parse::<RelaySourceArg>().is_err(),
            "empty public relay URL must be rejected"
        );

        let args = GatewayArgs {
            host: "127.0.0.1".to_string(),
            port: 19765,
            name: Some("relay-source-test".to_string()),
            remote_host: "127.0.0.1".to_string(),
            remote_port: 0,
            registry_dir: None,
            no_admin: Some(true),
            admin_path: "/admin".to_string(),
            stale_timeout_secs: 30,
            #[cfg(feature = "mdns")]
            discover_mdns: Some(false),
            relay_sources: vec![source],
            gateway_persist: Some(false),
            standby: false,
            gateway_idle_timeout_secs: Some(30),
            semantic_search_enabled: Some(false),
            daemon: false,
            pidfile: None,
            restart: false,
        };

        let cfg = build_gateway_config(&args, "relay-source-test");
        assert_eq!(cfg.relay_sources.len(), 1);
        assert_eq!(cfg.relay_sources[0].admin_url, "http://127.0.0.1:9872");
        assert_eq!(
            cfg.relay_sources[0].public_base_url,
            "http://127.0.0.1:9873"
        );
    }

    fn ephemeral_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    }

    async fn spawn_ready_backend() -> (u16, tokio::sync::oneshot::Sender<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new()
            .route(
                "/v1/readyz",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "process": true,
                        "dispatcher": true,
                        "dcc": true,
                    }))
                }),
            )
            .route(
                "/health",
                axum::routing::get(|| async { axum::Json(json!({"ok": true})) }),
            );
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await
                .ok();
        });
        (port, tx)
    }

    async fn wait_gateway_health_up(
        client: &reqwest::Client,
        port: u16,
        timeout: std::time::Duration,
    ) {
        let started = std::time::Instant::now();
        let url = format!("http://127.0.0.1:{port}/health");
        loop {
            if let Ok(response) = client.get(&url).send().await
                && response.status().is_success()
            {
                return;
            }
            assert!(
                started.elapsed() < timeout,
                "gateway did not answer /health within {timeout:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    async fn assert_gateway_health(client: &reqwest::Client, port: u16, context: &str) {
        let health = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await
            .unwrap_or_else(|err| panic!("gateway /health failed {context}: {err}"));
        assert!(
            health.status().is_success(),
            "gateway /health expected 2xx {context}, got {}",
            health.status()
        );
    }

    async fn wait_gateway_health_down(
        client: &reqwest::Client,
        port: u16,
        timeout: std::time::Duration,
    ) {
        let started = std::time::Instant::now();
        let url = format!("http://127.0.0.1:{port}/health");
        loop {
            match client.get(&url).send().await {
                Ok(response) if response.status().is_success() => {}
                _ => return,
            }
            assert!(
                started.elapsed() < timeout,
                "gateway stayed healthy after all routable backends disappeared"
            );
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }

    async fn cleanup_gateway_outcome(
        runner: &GatewayRunner,
        outcome: &mut meshy_dcc_gateway::ElectionOutcome,
    ) {
        if let Some(abort) = outcome.gateway_abort.take() {
            abort.abort();
        }
        if let Some(supervisor) = outcome.gateway_supervisor.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), supervisor).await;
        }
        if let Some(key) = outcome.sentinel_key.take() {
            let _ = runner.registry.deregister_async(key).await;
        }
    }

    fn standby_args(
        port: u16,
        registry: &std::path::Path,
        name: &str,
        standby: bool,
    ) -> GatewayArgs {
        GatewayArgs {
            host: "127.0.0.1".to_string(),
            port,
            name: Some(name.to_string()),
            remote_host: "127.0.0.1".to_string(),
            remote_port: 0,
            registry_dir: Some(registry.to_path_buf()),
            no_admin: Some(true),
            admin_path: "/admin".to_string(),
            stale_timeout_secs: 30,
            #[cfg(feature = "mdns")]
            discover_mdns: Some(false),
            relay_sources: Vec::new(),
            gateway_persist: Some(true),
            standby,
            gateway_idle_timeout_secs: Some(0),
            semantic_search_enabled: Some(false),
            daemon: false,
            pidfile: None,
            restart: false,
        }
    }

    /// The login service starts while another gateway (e.g. one a DCC app
    /// hosts) serves the port. With `--standby` it waits instead of exiting
    /// and takes the port over after that gateway stops.
    #[tokio::test]
    async fn standby_gateway_takes_over_after_the_owner_stops() {
        let dir = tempfile::tempdir().unwrap();
        let port = ephemeral_port();
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();

        let owner_args = standby_args(port, dir.path(), "app-hosted-owner", false);
        let owner = GatewayRunner::new(build_gateway_config(&owner_args, "app-hosted-owner"))
            .expect("creating owner runner");
        let mut owner_outcome = owner.run_election().await.expect("owner election");
        assert!(owner_outcome.is_gateway);
        wait_gateway_health_up(&client, port, std::time::Duration::from_secs(5)).await;

        // Without --standby the service process leaves at once.
        let plain = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run(standby_args(port, dir.path(), "service-plain", false)),
        )
        .await
        .expect("a gateway without --standby exits when the port has an owner");
        assert!(plain.is_ok());

        // With --standby it stays and does not disturb the owner. It logs
        // one line when it starts waiting, not one per check. The test
        // runtime has one thread, so the spawned task logs into `log`.
        // Only the standby line is checked: tracing caches per call site
        // whether anyone listens, so lines that tests running in parallel
        // also emit may not reach this thread-local subscriber.
        let log = CapturedLog::default();
        let _log_guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_writer(log.clone())
                .finish(),
        );
        let service = tokio::spawn(run(standby_args(port, dir.path(), "service-standby", true)));
        tokio::time::sleep(std::time::Duration::from_secs(STANDBY_POLL_SECS * 2 + 2)).await;
        assert!(
            !service.is_finished(),
            "the standby gateway must keep waiting"
        );
        assert_gateway_health(&client, port, "while the owner still runs").await;
        let waiting = log.text();
        assert_eq!(
            waiting.lines().count(),
            1,
            "a waiting standby gateway logs one line, got:\n{waiting}"
        );
        assert!(waiting.contains("standing by until it stops"), "{waiting}");

        // The owner stops (the DCC app closes); the standby takes the port.
        cleanup_gateway_outcome(&owner, &mut owner_outcome).await;
        wait_gateway_health_down(&client, port, std::time::Duration::from_secs(5)).await;
        wait_gateway_health_up(
            &client,
            port,
            std::time::Duration::from_secs(STANDBY_POLL_SECS * 3 + 5),
        )
        .await;
        assert!(
            !service.is_finished(),
            "the standby gateway now serves the port"
        );

        service.abort();
    }

    /// Log output a test reads back.
    #[derive(Clone, Default)]
    struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLog {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = CapturedLog;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Issue #1358 — the standalone gateway daemon must serve gateway-
    /// native endpoints **without any DCC backend being registered**. The
    /// daemon's `adapter_dcc = Some("gateway")` marker is what distinguishes
    /// it from a per-DCC server that happens to win the election.
    #[tokio::test]
    async fn standalone_daemon_serves_health_without_any_backend() {
        let dir = tempfile::tempdir().unwrap();
        let gw_port = ephemeral_port();
        let args = GatewayArgs {
            host: "127.0.0.1".to_string(),
            port: gw_port,
            name: Some("standalone-daemon-test".to_string()),
            remote_host: "127.0.0.1".to_string(),
            remote_port: 0,
            registry_dir: Some(dir.path().to_path_buf()),
            no_admin: Some(true),
            admin_path: "/admin".to_string(),
            stale_timeout_secs: 30,
            #[cfg(feature = "mdns")]
            discover_mdns: Some(false),
            relay_sources: Vec::new(),
            gateway_persist: Some(false),
            standby: false,
            gateway_idle_timeout_secs: Some(30),
            semantic_search_enabled: Some(false),
            daemon: false,
            pidfile: None,
            restart: false,
        };
        let cfg = build_gateway_config(&args, args.name.as_deref().unwrap());
        assert_eq!(
            cfg.adapter_dcc.as_deref(),
            Some("gateway"),
            "daemon-mode config must stamp the standalone marker"
        );

        let runner = GatewayRunner::new(cfg).expect("creating GatewayRunner");
        let mut outcome = runner
            .run_election()
            .await
            .expect("standalone daemon must win election on a free port");
        assert!(
            outcome.is_gateway,
            "standalone daemon must elect itself as the gateway"
        );

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();
        let health = client
            .get(format!("http://127.0.0.1:{gw_port}/health"))
            .send()
            .await
            .expect("daemon must answer /health without a DCC backend");
        assert!(health.status().is_success(), "/health expected 200 OK");

        if let Some(abort) = outcome.gateway_abort.take() {
            abort.abort();
        }
        if let Some(key) = outcome.sentinel_key.take() {
            let _ = runner.registry.deregister_async(key).await;
        }
    }

    #[tokio::test]
    async fn standalone_daemon_idle_shutdown_tracks_routable_live_instances() {
        let dir = tempfile::tempdir().unwrap();
        let gw_port = ephemeral_port();
        let args = GatewayArgs {
            host: "127.0.0.1".to_string(),
            port: gw_port,
            name: Some("standalone-daemon-liveness-e2e".to_string()),
            remote_host: "127.0.0.1".to_string(),
            remote_port: 0,
            registry_dir: Some(dir.path().to_path_buf()),
            no_admin: Some(true),
            admin_path: "/admin".to_string(),
            stale_timeout_secs: 30,
            #[cfg(feature = "mdns")]
            discover_mdns: Some(false),
            relay_sources: Vec::new(),
            gateway_persist: Some(false),
            standby: false,
            gateway_idle_timeout_secs: Some(1),
            semantic_search_enabled: Some(false),
            daemon: false,
            pidfile: None,
            restart: false,
        };
        let cfg = build_gateway_config(&args, args.name.as_deref().unwrap());
        let runner = GatewayRunner::new(cfg).expect("creating GatewayRunner");
        let mut outcome = runner
            .run_election()
            .await
            .expect("standalone daemon must win election on a free port");
        assert!(outcome.is_gateway);

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();
        wait_gateway_health_up(&client, gw_port, std::time::Duration::from_secs(5)).await;

        let (maya_port, maya_stop) = spawn_ready_backend().await;
        let (photoshop_port, photoshop_stop) = spawn_ready_backend().await;
        let maya = ServiceEntry::new("maya", "127.0.0.1", maya_port);
        let maya_key = maya.key();
        let photoshop = ServiceEntry::new("photoshop", "127.0.0.1", photoshop_port);
        let photoshop_key = photoshop.key();
        runner
            .registry
            .register_async(maya)
            .await
            .expect("register maya backend");
        runner
            .registry
            .register_async(photoshop)
            .await
            .expect("register photoshop backend");

        tokio::time::sleep(std::time::Duration::from_secs(7)).await;
        assert_gateway_health(
            &client,
            gw_port,
            "while two routable DCC backends are registered",
        )
        .await;

        runner
            .registry
            .deregister_async(maya_key)
            .await
            .expect("deregister first backend");
        let _ = maya_stop.send(());
        tokio::time::sleep(std::time::Duration::from_secs(7)).await;
        assert_gateway_health(&client, gw_port, "while one routable DCC backend remains").await;

        let _ = photoshop_stop.send(());
        runner
            .registry
            .update_status_async(photoshop_key, ServiceStatus::Unreachable)
            .await
            .expect("mark remaining backend unreachable");
        wait_gateway_health_down(&client, gw_port, std::time::Duration::from_secs(16)).await;
        cleanup_gateway_outcome(&runner, &mut outcome).await;
    }

    #[test]
    fn gateway_args_restart_flag_defaults_to_false() {
        let args = GatewayArgs {
            host: "127.0.0.1".to_string(),
            port: 19765,
            name: None,
            remote_host: "0.0.0.0".to_string(),
            remote_port: 59765,
            registry_dir: None,
            no_admin: Some(false),
            admin_path: "/admin".to_string(),
            stale_timeout_secs: 30,
            #[cfg(feature = "mdns")]
            discover_mdns: Some(false),
            relay_sources: Vec::new(),
            gateway_persist: Some(false),
            standby: false,
            gateway_idle_timeout_secs: Some(30),
            semantic_search_enabled: Some(false),
            daemon: false,
            pidfile: None,
            restart: false,
        };
        assert!(!args.restart, "restart flag must default to false");
    }

    #[test]
    fn gateway_args_restart_flag_can_be_set() {
        let mut args = GatewayArgs {
            host: "127.0.0.1".to_string(),
            port: 19765,
            name: None,
            remote_host: "0.0.0.0".to_string(),
            remote_port: 59765,
            registry_dir: None,
            no_admin: Some(false),
            admin_path: "/admin".to_string(),
            stale_timeout_secs: 30,
            #[cfg(feature = "mdns")]
            discover_mdns: Some(false),
            relay_sources: Vec::new(),
            gateway_persist: Some(false),
            standby: false,
            gateway_idle_timeout_secs: Some(30),
            semantic_search_enabled: Some(false),
            daemon: false,
            pidfile: Some(std::path::PathBuf::from("/tmp/gw.pid")),
            restart: false,
        };
        args.restart = true;
        assert!(args.restart);
        assert!(args.pidfile.is_some());
    }

    #[tokio::test]
    async fn restart_gateway_fails_without_pidfile() {
        let args = GatewayArgs {
            host: "127.0.0.1".to_string(),
            port: 19765,
            name: None,
            remote_host: "0.0.0.0".to_string(),
            remote_port: 0,
            registry_dir: None,
            no_admin: Some(true),
            admin_path: "/admin".to_string(),
            stale_timeout_secs: 30,
            #[cfg(feature = "mdns")]
            discover_mdns: Some(false),
            relay_sources: Vec::new(),
            gateway_persist: Some(false),
            standby: false,
            gateway_idle_timeout_secs: Some(30),
            semantic_search_enabled: Some(false),
            daemon: true,
            pidfile: None, // no pidfile → restart must fail
            restart: true,
        };
        let result = restart_gateway(&args).await;
        assert!(result.is_err(), "restart without --pidfile must fail");
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("--restart requires --pidfile"),
            "error must mention --pidfile: {err}"
        );
    }

    /// A host whose MCP endpoint answers the test's `ping` `delay` after it
    /// arrives. The returned `Notify` fires once the host has the ping. Other
    /// requests, such as the gateway's own `tools/list`, are answered at once.
    async fn spawn_slow_host(
        delay: std::time::Duration,
    ) -> (u16, std::sync::Arc<tokio::sync::Notify>) {
        let received = std::sync::Arc::new(tokio::sync::Notify::new());
        let notify = received.clone();
        let host = axum::Router::new()
            .route(
                "/v1/readyz",
                axum::routing::get(|| async {
                    axum::Json(json!({"process": true, "dispatcher": true, "dcc": true}))
                }),
            )
            .route(
                "/mcp",
                axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| {
                    let notify = notify.clone();
                    async move {
                        if request["method"] != "ping" {
                            return axum::Json(
                                json!({"jsonrpc": "2.0", "id": request["id"], "result": {"tools": []}}),
                            );
                        }
                        notify.notify_one();
                        tokio::time::sleep(delay).await;
                        axum::Json(json!({"jsonrpc": "2.0", "id": 1, "result": {"done": true}}))
                    }
                }),
            );
        let host_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host_port = host_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(host_listener, host).await;
        });
        (host_port, received)
    }

    /// Start the daemon's gateway on a runtime of its own that is dropped
    /// once `stop_gateway` returns, as the process exits after `run`. Send on
    /// the returned channel to stop it.
    async fn spawn_daemon(
        registry_dir: &std::path::Path,
        gw_port: u16,
    ) -> (
        std::sync::Arc<FileRegistry>,
        tokio::sync::oneshot::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        let args = GatewayArgs {
            host: "127.0.0.1".to_string(),
            port: gw_port,
            name: Some("standalone-daemon-drain".to_string()),
            remote_host: "127.0.0.1".to_string(),
            remote_port: 0,
            registry_dir: Some(registry_dir.to_path_buf()),
            no_admin: Some(true),
            admin_path: "/admin".to_string(),
            stale_timeout_secs: 30,
            #[cfg(feature = "mdns")]
            discover_mdns: Some(false),
            relay_sources: Vec::new(),
            gateway_persist: Some(false),
            standby: false,
            gateway_idle_timeout_secs: Some(30),
            semantic_search_enabled: Some(false),
            daemon: false,
            pidfile: None,
            restart: false,
        };
        let (registry_tx, registry_rx) = tokio::sync::oneshot::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let daemon = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let runner = GatewayRunner::new(build_gateway_config(&args, "drain")).unwrap();
                let mut outcome = runner.run_election().await.unwrap();
                assert!(outcome.is_gateway);
                let _ = registry_tx.send(runner.registry.clone());
                let _ = stop_rx.await;
                stop_gateway(&runner, &mut outcome).await;
            });
        });
        let registry = registry_rx.await.expect("the daemon must start");
        (registry, stop_tx, daemon)
    }

    /// Register a host and start a call to it through the daemon.
    async fn start_call(
        registry: &std::sync::Arc<FileRegistry>,
        gw_port: u16,
        host_port: u16,
    ) -> tokio::task::JoinHandle<reqwest::Result<String>> {
        let entry = ServiceEntry::new("blender", "127.0.0.1", host_port);
        let instance_id = entry.instance_id;
        registry.register_async(entry).await.unwrap();
        tokio::spawn(async move {
            reqwest::Client::new()
                .post(format!("http://127.0.0.1:{gw_port}/mcp/{instance_id}"))
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
                .send()
                .await?
                .text()
                .await
        })
    }

    /// On Unix, `gateway stop` and `gateway restart` send the daemon a
    /// termination signal. A call already in flight must still be answered
    /// before the process exits, and meanwhile the sentinel says the gateway
    /// is shutting down.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_the_daemon_answers_an_in_flight_call_before_exit() {
        let dir = tempfile::tempdir().unwrap();
        let gw_port = ephemeral_port();
        // Longer than the registry lock timeout (2 s), which bounds the
        // status write, so the status shows while the call is in flight.
        let (host_port, received) = spawn_slow_host(std::time::Duration::from_secs(3)).await;
        let (registry, stop_tx, daemon) = spawn_daemon(dir.path(), gw_port).await;
        let call = start_call(&registry, gw_port, host_port).await;
        received.notified().await;

        let _ = stop_tx.send(());
        let sentinel_status = |registry: &std::sync::Arc<FileRegistry>| {
            registry
                .list_all()
                .into_iter()
                .find(|entry| entry.dcc_type == GATEWAY_SENTINEL_DCC_TYPE)
                .map(|entry| entry.status)
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2500);
        while sentinel_status(&registry) != Some(ServiceStatus::ShuttingDown) {
            assert!(
                std::time::Instant::now() < deadline,
                "the sentinel must say the gateway is shutting down while it drains"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!call.is_finished(), "the call must still be in flight");
        let body = call
            .await
            .unwrap()
            .expect("the in-flight call must be answered before the daemon exits");
        assert!(body.contains(r#""done":true"#), "unexpected body: {body}");
        tokio::task::spawn_blocking(move || daemon.join())
            .await
            .unwrap()
            .expect("the daemon thread must exit cleanly");
        assert_eq!(sentinel_status(&registry), None, "the sentinel must go");
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", gw_port)).is_err(),
            "the stopped daemon must release its port"
        );
    }

    /// A stopping daemon refuses new calls at once, before its registry write,
    /// which can wait on the registry lock while a backend heartbeat holds it.
    /// A call already in flight still finishes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_the_daemon_refuses_new_calls_while_the_registry_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let gw_port = ephemeral_port();
        let (host_port, received) = spawn_slow_host(std::time::Duration::from_millis(1500)).await;
        let (registry, stop_tx, daemon) = spawn_daemon(dir.path(), gw_port).await;
        let call = start_call(&registry, gw_port, host_port).await;
        received.notified().await;

        // Hold the registry lock the way a writing process does.
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.path().join("services.lock"))
            .unwrap();
        lock.lock().unwrap();
        let _ = stop_tx.send(());
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while std::net::TcpStream::connect(("127.0.0.1", gw_port)).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "a stopping daemon must refuse new calls while the registry is locked"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        lock.unlock().unwrap();

        let body = call
            .await
            .unwrap()
            .expect("the in-flight call must be answered before the daemon exits");
        assert!(body.contains(r#""done":true"#), "unexpected body: {body}");
        tokio::task::spawn_blocking(move || daemon.join())
            .await
            .unwrap()
            .expect("the daemon thread must exit cleanly");
    }
}
