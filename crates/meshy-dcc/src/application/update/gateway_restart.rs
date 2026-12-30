//! Restart the local gateway after `update apply`, so the new server runs at
//! once. Only a standalone gateway on a loopback address of this computer is
//! restarted; one an app started is left alone, because stopping it would stop
//! that app's server. The outcome is read back from the new gateway, and a
//! restart is never retried.

use std::time::Duration;

use meshy_dcc_gateway_ensure::open_apps::{APPS_OPEN, AppsOpen};
use meshy_dcc_gateway_ensure::registered_service::replacement_idle_timeout;
use serde_json::{Value, json};

use crate::application::gateway_ctrl::{
    self, GatewayDaemonRequest, GatewayDaemonStartRequest, local_auto_gateway_target,
};
use crate::domain::rest::Endpoint;

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT_SECS: u64 = 10;
// As long as the CLI's auto-start waits: the successor cannot bind while the
// port is in TCP TIME_WAIT, and takes over as a challenger once it frees.
const START_TIMEOUT_SECS: u64 = 90;

/// What `/admin/api/health` says about the running gateway.
#[derive(Debug, Clone, PartialEq)]
struct Running {
    version: Option<String>,
    started_by: Option<String>,
    persist: bool,
    idle_timeout_secs: u64,
    network_listener: Option<String>,
}

impl Running {
    fn from_health(health: &Value) -> Self {
        let service = &health["service"];
        Self {
            version: health["version"].as_str().map(str::to_owned),
            started_by: service["started_by"].as_str().map(str::to_owned),
            // A daemon restart can also disable the idle timer with zero.
            persist: service["persist"].as_bool().unwrap_or(false)
                || service["idle_timeout_secs"].as_u64() == Some(0),
            idle_timeout_secs: service["idle_timeout_secs"]
                .as_u64()
                .unwrap_or(meshy_dcc_gateway_ensure::idle_timeout::SERVER_DEFAULT),
            network_listener: service["network_listener"].as_str().map(str::to_owned),
        }
    }
}

/// Restart the gateway at `base_url` when it runs a version other than
/// `target_version`, and report `status` with the old and new version.
pub async fn restart_local_gateway(base_url: &str, target_version: Option<&str>) -> Value {
    restart_local_gateway_with(base_url, target_version, None, false).await
}

/// As [`restart_local_gateway`], for `service install`: starts `gateway_bin`
/// in place of the server next to this CLI (the Meshy DCC app restarts onto
/// the copy it installed), and with `persist` keeps the new gateway running
/// when no DCC app is connected, as the installed service does. With
/// `persist`, a gateway already at `target_version` that would stop when idle
/// is restarted too.
pub async fn restart_local_gateway_with(
    base_url: &str,
    target_version: Option<&str>,
    gateway_bin: Option<std::path::PathBuf>,
    persist: bool,
) -> Value {
    let Some((host, port)) = local_auto_gateway_target(&Endpoint::new(base_url)) else {
        return skipped(
            "not_local",
            "The gateway is not on this computer; restart it where it runs.",
        );
    };
    let mut health = admin_health(&host, port).await;
    if health.is_none() && crate::application::gateway_ensure::gateway_health_ok(&host, port).await
    {
        // It may have come up between the two questions.
        health = admin_health(&host, port).await;
        if health.is_none() {
            return skipped(
                "version_unknown",
                "The gateway did not report its version; run `meshy-dcc gateway restart`.",
            );
        }
    }
    let before = match health {
        Some(health) => Running::from_health(&health),
        None if persist => {
            return match start_service(&host, port, target_version).await {
                Ok(version) => json!({"status":"started","new_version":version}),
                Err(error) => json!({"status":"failed","message":format!("{error:#}")}),
            };
        }
        None => {
            return json!({
                "status": "not_running",
                "message": "No gateway is running; the next command starts the new one.",
            });
        }
    };
    if let Some(outcome) = refuse(&before, target_version, persist) {
        return outcome;
    }
    let mut start = start_request(&host, port, &before);
    start.gateway_bin = gateway_bin;
    if persist {
        start.gateway_idle_timeout_secs = 0;
    }
    let restart = gateway_ctrl::run_gateway_daemon(restart_request(start, persist))
        .await
        .map(drop);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let restart = match restart {
        Ok(()) if persist => restart_service(&host, port).await,
        outcome => outcome,
    };
    let after = admin_health(&host, port)
        .await
        .map(|health| Running::from_health(&health));
    verify(
        &before,
        after.as_ref(),
        target_version,
        persist,
        restart.err(),
    )
}

/// Whether [`restart_local_gateway_with`] would stop the running gateway to
/// put the service of `target_version` in its place.
#[cfg(target_os = "macos")]
pub async fn service_install_stops_gateway(base_url: &str, target_version: &str) -> bool {
    let Some((host, port)) = local_auto_gateway_target(&Endpoint::new(base_url)) else {
        return false;
    };
    admin_health(&host, port).await.is_some_and(|health| {
        refuse(&Running::from_health(&health), Some(target_version), true).is_none()
    })
}

fn restart_request(
    start: GatewayDaemonStartRequest,
    service_install: bool,
) -> GatewayDaemonRequest {
    // Retain the normal ownership checks before stopping the old process.
    // Only launchd or systemd should start the replacement for a registered
    // service.
    if cfg!(any(target_os = "linux", target_os = "macos")) && service_install {
        return GatewayDaemonRequest::Stop(gateway_ctrl::GatewayDaemonStopRequest {
            host: start.host,
            port: start.port,
            registry_dir: start.registry_dir,
            wait_timeout_secs: STOP_TIMEOUT_SECS,
        });
    }
    GatewayDaemonRequest::Restart {
        start,
        stop_timeout_secs: STOP_TIMEOUT_SECS,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn restart_service(host: &str, port: u16) -> anyhow::Result<()> {
    crate::application::service::restart_service()?;
    meshy_dcc_gateway_ensure::wait_gateway_ready(
        host,
        port,
        Duration::from_secs(START_TIMEOUT_SECS),
    )
    .await
}

#[cfg(any(windows, test))]
fn run_service_launcher(command: &mut std::process::Command) -> anyhow::Result<()> {
    // The launcher logs the detached process ID to stderr even on success.
    let output = command.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        let status = output.status;
        if detail.is_empty() {
            anyhow::bail!("Background service startup failed ({status}).");
        }
        anyhow::bail!("Background service startup failed ({status}): {detail}");
    }
    Ok(())
}

/// Registration starts the macOS LaunchAgent and the Linux service. Windows only
/// records a Run entry, so run the same command now. Wait for the service on
/// every system.
async fn start_service(
    host: &str,
    port: u16,
    target: Option<&str>,
) -> anyhow::Result<Option<String>> {
    #[cfg(windows)]
    let _lock = {
        let registry = crate::application::gateway_ensure::default_registry_dir()?;
        std::fs::create_dir_all(&registry)?;
        match meshy_dcc_gateway_ensure::acquire_launch_lock(&registry.join("gateway-launch.lock")) {
            Ok(lock) => {
                if !meshy_dcc_gateway_ensure::gateway_health_ok(host, port).await {
                    let mut command = crate::application::service::windows_start_command(
                        &std::env::current_exe()?,
                    );
                    command.env("MESHY_DCC_GATEWAY_PORT", port.to_string());
                    run_service_launcher(&mut command)?;
                }
                Some(lock)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
            Err(error) => return Err(error.into()),
        }
    };
    let timeout = Duration::from_secs(meshy_dcc_gateway_ensure::resolve_ensure_timeout_secs(0));
    meshy_dcc_gateway_ensure::wait_gateway_ready(host, port, timeout).await?;
    let health = admin_health(host, port)
        .await
        .ok_or_else(|| anyhow::anyhow!("Could not verify the background service."))?;
    let running = Running::from_health(&health);
    anyhow::ensure!(
        running.persist && target.is_none_or(|target| running.version.as_deref() == Some(target)),
        "Could not verify the installed background service. Run `meshy-dcc gateway status` to check."
    );
    Ok(running.version)
}

/// Why this gateway must not, or need not, be restarted.
fn refuse(before: &Running, target_version: Option<&str>, persist: bool) -> Option<Value> {
    if before.started_by.as_deref() != Some("gateway") {
        let app = before.started_by.as_deref().unwrap_or("an app");
        return Some(json!({
            "status": "skipped",
            "reason": "started_by_app",
            "started_by": before.started_by,
            "old_version": before.version,
            "message": format!(
                "The gateway was started by {app}; it runs the new version after {app} restarts."
            ),
        }));
    }
    let lifetime_ok = before.persist || !persist;
    if target_version.is_some() && before.version.as_deref() == target_version && lifetime_ok {
        return Some(json!({
            "status": "not_needed",
            "old_version": before.version,
            "new_version": before.version,
        }));
    }
    // A manual LAN binding is not permission to expose a port at every
    // login. Leave that process serving its clients while the service waits.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if persist && before.network_listener.is_some() {
        return Some(skipped(
            "network_listener",
            "Kept the existing network listener running. Restart it with your network settings to use the installed service version.",
        ));
    }
    None
}

/// Judge the restart by what the gateway reports afterwards.
fn verify(
    before: &Running,
    after: Option<&Running>,
    target_version: Option<&str>,
    persist: bool,
    error: Option<anyhow::Error>,
) -> Value {
    if let Some(open) = error.as_ref().and_then(|it| it.downcast_ref::<AppsOpen>()) {
        return json!({
            "status": "failed",
            "reason": APPS_OPEN,
            "processes": open.apps,
            "old_version": before.version,
            "new_version": after.and_then(|after| after.version.clone()),
            "message": open.to_string(),
        });
    }
    let message = error.as_ref().map(|error| format!("{error:#}"));
    let Some(after) = after else {
        // Nothing answers. After a refused restart that means it is stopped;
        // after an accepted one it may still be starting.
        return match message {
            Some(message) => json!({
                "status": "failed",
                "old_version": before.version,
                "new_version": null,
                "message": format!("{}. No gateway is running; the next command starts one.", message.trim_end_matches('.')),
            }),
            None => json!({
                "status": "unknown",
                "old_version": before.version,
                "new_version": null,
                "message": "The gateway did not answer after the restart; check `meshy-dcc gateway status`.",
            }),
        };
    };
    let version_ok = match target_version {
        Some(target) => after.version.as_deref() == Some(target),
        None => after.version != before.version,
    };
    let lifetime_ok = after.persist || !persist;
    let updated = version_ok && lifetime_ok;
    let status = if updated { "restarted" } else { "failed" };
    let message = match (updated, message) {
        (true, _) => None,
        (false, Some(message)) => Some(message),
        (false, None) if version_ok => Some(
            "The gateway restarted but stops when idle; run `meshy-dcc service install` again."
                .to_owned(),
        ),
        (false, None) => Some(format!(
            "The gateway still runs {}; run `meshy-dcc gateway restart`.",
            after.version.as_deref().unwrap_or("an unknown version")
        )),
    };
    json!({
        "status": status,
        "old_version": before.version,
        "new_version": after.version,
        "message": message,
    })
}

fn start_request(host: &str, port: u16, before: &Running) -> GatewayDaemonStartRequest {
    let (remote_host, remote_port) = before
        .network_listener
        .as_deref()
        .and_then(|addr| addr.parse::<std::net::SocketAddr>().ok())
        .map_or(("127.0.0.1".to_owned(), 0), |addr| {
            (addr.ip().to_string(), addr.port())
        });
    GatewayDaemonStartRequest {
        host: host.to_owned(),
        port,
        name: std::env::var("MESHY_DCC_GATEWAY_NAME")
            .ok()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| Some("meshy-dcc-gateway".to_owned())),
        registry_dir: None,
        remote_host,
        remote_port,
        // 0 keeps a persistent gateway running, as it was.
        gateway_idle_timeout_secs: if before.persist {
            0
        } else {
            replacement_idle_timeout(host, port, before.idle_timeout_secs)
        },
        gateway_bin: None,
        wait_timeout_secs: START_TIMEOUT_SECS,
    }
}

async fn admin_health(host: &str, port: u16) -> Option<Value> {
    let client = meshy_dcc_gateway_ensure::local_client_builder()
        .timeout(PROBE_TIMEOUT)
        .build()
        .ok()?;
    let response = client
        .get(format!("http://{host}:{port}/admin/api/health"))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().await.ok()
}

fn skipped(reason: &str, message: &str) -> Value {
    json!({ "status": "skipped", "reason": reason, "message": message })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_launcher_only_reports_stderr_on_failure() {
        use std::process::Command;

        // Run in a child so the test observes inherited stderr as PowerShell would.
        if std::env::var_os("TEST_SERVICE_LAUNCHER").is_some() {
            let launch = |code: u8| {
                #[cfg(windows)]
                let mut command = Command::new("cmd.exe");
                #[cfg(windows)]
                command.args([
                    "/d",
                    "/c",
                    &format!("echo diagnostic 1>&2 & exit /b {code}"),
                ]);
                #[cfg(not(windows))]
                let mut command = Command::new("sh");
                #[cfg(not(windows))]
                command.args(["-c", &format!("echo diagnostic >&2; exit {code}")]);
                run_service_launcher(&mut command)
            };
            launch(0).unwrap();
            let message = launch(17).unwrap_err().to_string();
            assert!(
                message.contains("17") && message.contains("diagnostic"),
                "{message}"
            );
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("service_launcher_only_reports_stderr_on_failure")
            .env("TEST_SERVICE_LAUNCHER", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn running(version: &str, started_by: &str) -> Running {
        Running::from_health(&json!({
            "version": version,
            "service": {"started_by": started_by, "persist": false, "idle_timeout_secs": 30},
        }))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn service_upgrade_leaves_the_replacement_to_the_service() {
        let start = start_request("127.0.0.1", 19884, &running("0.3.0", "gateway"));
        assert!(matches!(
            restart_request(start.clone(), false),
            GatewayDaemonRequest::Restart { .. }
        ));
        assert!(
            matches!(restart_request(start, true), GatewayDaemonRequest::Stop(stop) if stop.port == 19884)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn service_install_waits_for_the_service_but_update_does_not_start_one() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            // Both calls initially find the port unready on admin and health.
            for (index, mut socket) in listener.incoming().flatten().enumerate() {
                let mut request = [0; 2048];
                let _ = socket.read(&mut request);
                let status = if index < 4 { "503 Starting" } else { "200 OK" };
                let body = match request.starts_with(b"GET /health ") {
                    true => r#"{"service":"meshy-dcc-gateway"}"#,
                    false => {
                        r#"{"version":"1.0.0","service":{"started_by":"gateway","persist":true}}"#
                    }
                };
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                if index >= 4 && request.starts_with(b"GET /admin/api/health ") {
                    break;
                }
            }
        });
        assert_eq!(
            restart_local_gateway(&url, Some("1.0.0")).await["status"],
            "not_running"
        );
        let outcome = restart_local_gateway_with(&url, Some("1.0.0"), None, true).await;
        assert_eq!(outcome["status"], "started", "{outcome}");
        server.join().unwrap();
    }

    /// `service install` asks while the service it started is coming up.
    #[tokio::test]
    async fn a_gateway_that_comes_up_between_two_questions_is_recognized() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for (index, mut socket) in listener.incoming().flatten().enumerate() {
                let _ = socket.read(&mut [0; 2048]);
                let status = if index == 0 { "503 Starting" } else { "200 OK" };
                let body =
                    r#"{"version":"1.0.0","service":{"started_by":"gateway","persist":true}}"#;
                // `/health` names the service where the admin API describes it.
                let body = match index {
                    1 => r#"{"service":"meshy-dcc-gateway"}"#,
                    _ => body,
                };
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let outcome = restart_local_gateway_with(&url, Some("1.0.0"), None, true).await;
        assert_eq!(outcome["status"], "not_needed", "{outcome}");
    }

    #[test]
    fn an_app_hosted_gateway_is_never_restarted() {
        let outcome = refuse(&running("0.2.1", "blender"), Some("0.2.2"), true).unwrap();
        assert_eq!(outcome["status"], "skipped");
        assert_eq!(outcome["reason"], "started_by_app");
    }

    #[test]
    fn a_gateway_on_the_target_version_is_left_running() {
        let outcome = refuse(&running("0.2.2", "gateway"), Some("0.2.2"), false).unwrap();
        assert_eq!(outcome["status"], "not_needed");
        assert!(refuse(&running("0.2.1", "gateway"), Some("0.2.2"), false).is_none());
    }

    #[test]
    fn service_install_makes_an_idle_stopping_gateway_persistent() {
        let idle_stopping = running("0.2.2", "gateway");
        assert!(refuse(&idle_stopping, Some("0.2.2"), true).is_none());
        let no_idle_timer = Running::from_health(&json!({
            "version": "0.2.2",
            "service": {"started_by": "gateway", "persist": false, "idle_timeout_secs": 0}
        }));
        assert_eq!(
            refuse(&no_idle_timer, Some("0.2.2"), true).unwrap()["status"],
            "not_needed"
        );
        let mut persistent = running("0.2.2", "gateway");
        persistent.persist = true;
        assert_eq!(
            refuse(&persistent, Some("0.2.2"), true).unwrap()["status"],
            "not_needed"
        );

        let restarted = verify(&idle_stopping, Some(&persistent), Some("0.2.2"), true, None);
        assert_eq!(restarted["status"], "restarted");
        let still_idle = verify(
            &idle_stopping,
            Some(&idle_stopping),
            Some("0.2.2"),
            true,
            None,
        );
        assert_eq!(still_idle["status"], "failed");
    }

    #[test]
    fn the_new_version_must_answer_after_the_restart() {
        let before = running("0.2.1", "gateway");
        let restarted = verify(
            &before,
            Some(&running("0.2.2", "gateway")),
            Some("0.2.2"),
            false,
            None,
        );
        assert_eq!(restarted["status"], "restarted");
        assert_eq!(restarted["old_version"], "0.2.1");
        assert_eq!(restarted["new_version"], "0.2.2");

        let stale = verify(
            &before,
            Some(&running("0.2.1", "gateway")),
            Some("0.2.2"),
            false,
            None,
        );
        assert_eq!(stale["status"], "failed");
    }

    #[test]
    fn silence_after_an_accepted_restart_is_unknown() {
        let before = running("0.2.1", "gateway");
        assert_eq!(
            verify(&before, None, Some("0.2.2"), false, None)["status"],
            "unknown"
        );
        let refused = verify(
            &before,
            None,
            Some("0.2.2"),
            false,
            Some(anyhow::anyhow!("refusing")),
        );
        assert_eq!(refused["status"], "failed");
    }

    #[test]
    fn a_persistent_gateway_restarts_persistent_with_its_listener() {
        let mut before = running("0.2.1", "gateway");
        before.persist = true;
        before.network_listener = Some("0.0.0.0:19766".into());
        let request = start_request("127.0.0.1", 19865, &before);
        assert_eq!(request.gateway_idle_timeout_secs, 0);
        assert_eq!(
            (request.remote_host.as_str(), request.remote_port),
            ("0.0.0.0", 19766)
        );
        assert!(refuse(&before, Some("0.2.2"), false).is_none());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let outcome = refuse(&before, Some("0.2.2"), true).unwrap();
            assert_eq!(outcome["status"], "skipped");
            assert_eq!(outcome["reason"], "network_listener");
            assert_eq!(
                refuse(&before, Some("0.2.1"), true).unwrap()["status"],
                "not_needed"
            );
        }
    }

    /// The replacement of a gateway that ran as each release records it: one
    /// that stayed up still says so, although 0.4.0 and 0.4.1 did not record
    /// their options, and an idle timeout someone chose stays.
    #[cfg(feature = "gateway")]
    #[test]
    fn a_replacement_keeps_the_lifetime_each_release_recorded() {
        use clap::Parser;
        use meshy_dcc_gateway_ensure::gateway_command_args;
        use meshy_dcc_gateway_ensure::launch_flags::LAUNCH_FLAGS_METADATA;
        use meshy_dcc_sidecar::gateway_daemon::{GatewayArgs, build_gateway_config};
        use meshy_dcc_transport::discovery::file_registry::FileRegistry;
        use meshy_dcc_transport::discovery::types::{GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry};

        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: GatewayArgs,
        }
        let set = Some("--gateway-persist");
        let off = Some("--gateway-persist=false");
        for (version, persist, idle, recorded, expected) in [
            ("0.4.0", true, 30, None, (true, 0)),
            ("0.4.1", true, 30, None, (true, 0)),
            ("0.4.2", true, 30, set, (true, 0)),
            // What replaced a 0.4.0 or 0.4.1 service.
            ("0.4.2", false, 0, None, (true, 0)),
            ("0.4.0", false, 600, None, (false, 600)),
            ("0.4.2", false, 600, off, (false, 600)),
            ("0.4.2", false, 0, off, (false, 0)),
        ] {
            let case = format!("{version} persist={persist} idle={idle} {recorded:?}");
            let dir = tempfile::tempdir().unwrap();
            let pid = std::process::id();
            let mut entry = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", 19884);
            entry.pid = Some(pid);
            for (key, value) in [
                ("gateway_process_pid", Some(pid.to_string())),
                ("gateway_persist", Some(persist.to_string())),
                ("gateway_idle_timeout_secs", Some(idle.to_string())),
                (LAUNCH_FLAGS_METADATA, recorded.map(str::to_owned)),
            ] {
                if let Some(value) = value {
                    entry.metadata.insert(key.into(), value);
                }
            }
            let registry = FileRegistry::new(dir.path().to_path_buf()).unwrap();
            registry.register(entry).unwrap();
            let before = Running::from_health(&json!({
                "version": version,
                "service": {"started_by": "gateway", "persist": persist, "idle_timeout_secs": idle},
            }));

            let start = start_request("127.0.0.1", 19884, &before);
            let mut command = gateway_command_args(
                &start.host,
                start.port,
                start.name.as_deref(),
                &start.remote_host,
                start.remote_port,
                start.gateway_idle_timeout_secs,
            );
            command.extend(gateway_ctrl::recorded_launch_flags(dir.path(), pid).args());
            let gateway = Cli::try_parse_from(command).unwrap().args;
            let config = build_gateway_config(&gateway, "replacement");
            assert_eq!(
                (config.gateway_persist, config.gateway_idle_timeout_secs),
                expected,
                "{case}"
            );
        }
    }
}
