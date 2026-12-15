//! Shared binary update check, download, and staging service used by both
//! `meshy-dcc update` and `POST /admin/api/update`.

use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use meshy_dcc_lifecycle::domain::rest::Endpoint;
use meshy_dcc_updater::package_manager::{self, PackageManagerMarker};
use meshy_dcc_updater::{UpdateError, UpdateInfo, Updater};
use serde_json::{Value, json};

/// Installed CLI binary name.
pub const CLI_BINARY_NAME: &str = "meshy-dcc";
/// Installed standalone gateway/server binary name.
pub const SERVER_BINARY_NAME: &str = "meshy-dcc-server";
/// Meshy product version; crates, wheels, and releases share it.
pub const CLI_VERSION: &str = meshy_dcc_updater::meshy_release::PRODUCT_VERSION;

pub const SUCCESS_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
pub const FAILURE_RETRY_INTERVAL_SECS: u64 = 60 * 60;

const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const VERSION_PROBE_POLL: Duration = Duration::from_millis(20);

/// Parse a release version from `--version` output (such as `"meshy-dcc 0.2.9"`,
/// `"meshy-dcc-server 0.3.0"`, or `"v0.2.9"`).
#[must_use]
pub fn parse_binary_version_output(output: &str) -> Option<String> {
    let line = output.lines().find(|line| !line.trim().is_empty())?.trim();
    let token = line.split_whitespace().last()?;
    let version = token.trim().strip_prefix('v').unwrap_or(token.trim());
    is_valid_version_token(version).then(|| version.to_owned())
}

fn is_valid_version_token(version: &str) -> bool {
    if version.is_empty() || version.len() > 128 {
        return false;
    }
    if !version
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        return false;
    }
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let mut segments = core.split('.');
    let first = segments.next().unwrap_or_default();
    let second = segments.next().unwrap_or_default();
    !first.is_empty()
        && !second.is_empty()
        && first.bytes().all(|b| b.is_ascii_digit())
        && second.bytes().all(|b| b.is_ascii_digit())
        && segments.all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
}

fn same_executable(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => crate::current_exe::resolve(left) == crate::current_exe::resolve(right),
    }
}

/// Resolve the installed build version of `target_exe`.
///
/// When `target_exe` refers to the currently running executable, returns
/// `current_process_version` directly without spawning a subprocess. For a
/// sibling binary on disk, probes `target_exe --version` with
/// `LEAVE_STAGED_UPDATE_ENV=1` so probing never applies a pending update stage.
pub async fn resolve_installed_binary_version(
    target_exe: &Path,
    current_process_version: &str,
) -> Result<String, String> {
    let target = target_exe.to_path_buf();
    let current = current_process_version.to_owned();
    tokio::task::spawn_blocking(move || {
        resolve_installed_binary_version_blocking(&target, &current)
    })
    .await
    .map_err(|err| format!("resolving installed binary version failed: {err}"))?
}

fn resolve_installed_binary_version_blocking(
    target_exe: &Path,
    current_process_version: &str,
) -> Result<String, String> {
    if crate::current_exe::current_exe()
        .ok()
        .is_some_and(|me| same_executable(target_exe, &me))
    {
        return Ok(current_process_version.to_owned());
    }
    probe_binary_version(target_exe)
}

fn probe_binary_version(path: &Path) -> Result<String, String> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};

    let mut command = Command::new(path);
    command
        .arg("--version")
        .env(
            meshy_dcc_updater::leave_staged::LEAVE_STAGED_UPDATE_ENV,
            "1",
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = command.spawn().map_err(|err| {
        format!(
            "failed to determine installed version of {}: {err}",
            path.display()
        )
    })?;
    let deadline = std::time::Instant::now() + VERSION_PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "probing installed version of {} timed out after {} s",
                        path.display(),
                        VERSION_PROBE_TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(VERSION_PROBE_POLL);
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "waiting for version probe of {} failed: {err}",
                    path.display()
                ));
            }
        }
    };

    let mut stdout = String::new();
    if let Some(mut pipe) = child.stdout.take() {
        let _ = pipe.read_to_string(&mut stdout);
    }
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }

    if !status.success() {
        let detail = stderr.trim();
        let detail = if detail.is_empty() {
            format!("exited with status {status}")
        } else {
            detail.to_string()
        };
        return Err(format!(
            "failed to determine installed version of {}: {detail}",
            path.display()
        ));
    }

    parse_binary_version_output(&stdout)
        .or_else(|| parse_binary_version_output(&stderr))
        .ok_or_else(|| {
            format!(
                "could not parse installed version from {} --version output",
                path.display()
            )
        })
}

/// Which executable a staged binary update is bound to.
#[derive(Debug, Clone, Copy)]
pub enum StageTarget<'a> {
    /// Bind the staged update to `std::env::current_exe()` (the `meshy-dcc` CLI).
    CurrentExe,
    /// Bind the staged update to an explicit executable path (used by the
    /// gateway when staging updates in-process for a sibling `meshy-dcc`).
    Explicit(Option<&'a Path>),
}

/// Service for checking and applying binary updates through the gateway.
pub struct UpdateService {
    updater: Updater,
}

impl UpdateService {
    #[must_use]
    pub fn new(gateway_url: &str, binary_name: &str, current_version: &str) -> Self {
        Self {
            updater: Updater::new(gateway_url, binary_name, current_version),
        }
    }

    #[must_use]
    pub fn with_endpoint(endpoint: &Endpoint, binary_name: &str, current_version: &str) -> Self {
        Self::new(&endpoint.base_url, binary_name, current_version)
    }

    /// Check for available updates and return the stable agent-facing contract.
    pub async fn check_update(&self) -> anyhow::Result<Value> {
        let (payload, success) = match self.updater.check_update_json().await {
            Ok(payload) => {
                let success = payload.success && payload.body.get("error").is_none();
                (payload.body, success)
            }
            Err(error) => (
                json!({
                    "status": "check_failed",
                    "error": "update_check_failed",
                    "message": error.to_string(),
                    "update_available": false,
                    "binary_name": self.updater.binary_name(),
                }),
                false,
            ),
        };
        let manager = package_manager::detect().map(|marker| marker.manager);
        Ok(enrich_check_payload(
            payload,
            success,
            "live",
            unix_timestamp(),
            manager.as_deref(),
        ))
    }

    /// Check for and apply an update (download + stage for next launch).
    ///
    /// Returns a `managed_by_package_manager` envelope instead of downloading
    /// when the binary belongs to a package manager: replacing `current_exe`
    /// would silently undo the version the manager installed.
    pub async fn apply_update(&self, confirmed: bool) -> anyhow::Result<Value> {
        if let Some(marker) = package_manager::detect() {
            return Ok(package_managed_payload(&marker));
        }
        let check = self.updater.check_update().await;
        apply_checked_update(
            self.updater.binary_name(),
            check,
            confirmed,
            StageTarget::CurrentExe,
        )
        .await
    }
}

/// Apply an already-evaluated update check (download + verify + stage).
///
/// Shared by both `meshy-dcc update apply` (which queries `/v1/update/check`)
/// and `POST /admin/api/update` (which evaluates the gateway's update manifest
/// directly in-process without spawning `meshy-dcc`).
pub async fn apply_checked_update(
    binary_name: &str,
    check_result: Result<UpdateInfo, UpdateError>,
    confirmed: bool,
    target: StageTarget<'_>,
) -> anyhow::Result<Value> {
    let marker = match target {
        StageTarget::CurrentExe => package_manager::detect(),
        StageTarget::Explicit(Some(path)) => package_manager::read_marker_for(path),
        StageTarget::Explicit(None) => package_manager::detect(),
    };
    if let Some(marker) = marker {
        return Ok(package_managed_payload(&marker));
    }

    let info = match check_result {
        Ok(info) => info,
        Err(error) => {
            return Ok(enrich_check_payload(
                json!({
                    "status": "check_failed",
                    "error": "update_check_failed",
                    "message": error.to_string(),
                    "update_available": false,
                    "binary_name": binary_name,
                }),
                false,
                "live",
                unix_timestamp(),
                None,
            ));
        }
    };

    if !info.update_available {
        return Ok(enrich_check_payload(
            json!({
                "status": "up-to-date",
                "current_version": info.current_version,
                "latest_version": info.latest_version,
                "update_available": false,
                "binary_name": binary_name,
                "message": "Already running the latest version."
            }),
            true,
            "live",
            unix_timestamp(),
            None,
        ));
    }

    if !confirmed {
        return Ok(enrich_check_payload(
            json!({
                "status": "confirmation_required",
                "error": "confirmation_required",
                "message": "User confirmation is required before downloading an update.",
                "current_version": info.current_version,
                "latest_version": info.latest_version,
                "update_available": true,
                "binary_name": binary_name,
                "release_notes": info.release_notes,
            }),
            true,
            "live",
            unix_timestamp(),
            None,
        ));
    }

    let explicit_target = match target {
        StageTarget::CurrentExe => None,
        StageTarget::Explicit(Some(path)) => Some(path.to_path_buf()),
        StageTarget::Explicit(None) => {
            return Ok(enrich_check_payload(
                json!({
                    "status": "failed",
                    "error": "cli_not_found",
                    "message": "meshy-dcc was not found next to the gateway",
                    "current_version": info.current_version,
                    "latest_version": info.latest_version,
                    "update_available": true,
                    "binary_name": binary_name,
                }),
                false,
                "live",
                unix_timestamp(),
                None,
            ));
        }
    };

    let updater = Updater::for_download(binary_name, &info.current_version);
    let downloaded = updater.download_verified_update(&info).await?;
    let downloaded_path = downloaded.path().to_path_buf();
    let sha256 = downloaded.sha256().clone();
    let stage_binary = binary_name.to_owned();
    let source_version = info.current_version.clone();
    let stage_downloaded = downloaded_path.clone();

    tokio::task::spawn_blocking(move || match explicit_target {
        Some(target_exe) => Updater::stage_verified_update_for(
            &stage_downloaded,
            &stage_binary,
            &target_exe,
            &source_version,
            &sha256,
        ),
        None => Updater::stage_verified_update(&stage_downloaded, &stage_binary, &sha256),
    })
    .await
    .context("staging update task failed")??;

    let mut payload = enrich_check_payload(
        json!({
            "status": "staged",
            "current_version": info.current_version,
            "latest_version": info.latest_version,
            "update_available": true,
            "binary_name": binary_name,
            "staged_at": downloaded_path.to_string_lossy(),
            "message": "Update downloaded and staged. It will be applied on the next CLI launch.",
        }),
        true,
        "live",
        unix_timestamp(),
        None,
    );
    payload["version_status"] = Value::String("staged".into());
    Ok(payload)
}

/// Download and stage an update for `meshy-dcc-server` bound to `target_exe`,
/// returning the `server_update` JSON contract shared with
/// `meshy-dcc-server update apply`.
pub async fn stage_server_update_from_check(
    check_result: Result<UpdateInfo, UpdateError>,
    target_exe: &Path,
) -> Value {
    stage_gateway_update_from_check(SERVER_BINARY_NAME, check_result, target_exe).await
}

/// Use the same release asset and update slot that the gateway will check on startup.
pub async fn stage_gateway_update_from_check(
    binary_name: &'static str,
    check_result: Result<UpdateInfo, UpdateError>,
    target_exe: &Path,
) -> Value {
    if let Some(marker) = package_manager::read_marker_for(target_exe) {
        return json!({
            "status": "failed",
            "message": marker.blocked_message(),
        });
    }

    let info = match check_result {
        Ok(info) => info,
        Err(UpdateError::Gateway { error, .. })
            if binary_name == SERVER_BINARY_NAME && error == "binary_not_found" =>
        {
            return json!({
                "status": "retired",
                "message": "Standalone meshy-dcc-server is retired in this release; meshy-dcc runs the gateway directly.",
            });
        }
        Err(error) => {
            return json!({
                "status": "failed",
                "message": error.to_string(),
            });
        }
    };

    if !info.update_available {
        return json!({
            "status": "up-to-date",
            "current_version": info.current_version,
            "latest_version": info.latest_version,
            "message": "Already running the latest version.",
        });
    }

    let updater = Updater::for_download(binary_name, &info.current_version);
    let downloaded = match updater.download_verified_update(&info).await {
        Ok(asset) => asset,
        Err(error) => {
            return json!({
                "status": "failed",
                "message": error.to_string(),
            });
        }
    };

    let downloaded_path = downloaded.path().to_path_buf();
    let sha256 = downloaded.sha256().clone();
    let target_exe = target_exe.to_path_buf();
    let source_version = info.current_version.clone();
    let stage_downloaded = downloaded_path.clone();
    let staged = tokio::task::spawn_blocking(move || {
        Updater::stage_verified_update_for(
            &stage_downloaded,
            binary_name,
            &target_exe,
            &source_version,
            &sha256,
        )
    })
    .await;

    match staged {
        Ok(Ok(())) => json!({
            "status": "staged",
            "current_version": info.current_version,
            "latest_version": info.latest_version,
            "staged_at": [downloaded_path.to_string_lossy()],
            "message": "Update downloaded and staged. Restart the server to apply it.",
        }),
        Ok(Err(error)) => json!({
            "status": "failed",
            "message": error.to_string(),
        }),
        Err(error) => json!({
            "status": "failed",
            "message": format!("staging server update task failed: {error}"),
        }),
    }
}

fn enrich_check_payload(
    mut payload: Value,
    success: bool,
    source: &str,
    checked_at_unix_secs: u64,
    manager: Option<&str>,
) -> Value {
    let Some(object) = payload.as_object_mut() else {
        return payload;
    };
    let update_available = object
        .get("update_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let binary_name = object
        .get("binary_name")
        .and_then(Value::as_str)
        .unwrap_or(CLI_BINARY_NAME)
        .to_string();
    let version_status = if !success {
        "check_failed"
    } else if update_available {
        "update_available"
    } else {
        "up_to_date"
    };
    object.insert(
        "version_status".into(),
        Value::String(version_status.into()),
    );
    object.insert(
        "check".into(),
        json!({
            "source": source,
            "checked_at_unix_secs": checked_at_unix_secs,
            "cache_age_secs": 0,
            "next_check_after_secs": if success {
                SUCCESS_CHECK_INTERVAL_SECS
            } else {
                FAILURE_RETRY_INTERVAL_SECS
            },
        }),
    );
    object.insert(
        "compatibility".into(),
        json!({
            "status": if !success {
                "unknown"
            } else if update_available {
                "eligible"
            } else {
                "current"
            },
            "target": platform_target(),
            "basis": if update_available {
                "gateway_manifest_asset"
            } else {
                "version_check"
            },
        }),
    );
    object.insert("update_policy".into(), update_policy(&binary_name, manager));
    payload
}

/// Mark an update payload as coming from the local cache with the given age.
#[must_use]
pub fn mark_cached(mut payload: Value, cache_age_secs: u64) -> Value {
    if let Some(check) = payload.get_mut("check").and_then(Value::as_object_mut) {
        check.insert("source".into(), Value::String("cache".into()));
        check.insert("cache_age_secs".into(), cache_age_secs.into());
    }
    payload
}

/// Describe how an update may be applied for one binary.
fn update_policy(binary_name: &str, manager: Option<&str>) -> Value {
    let is_cli = binary_name == CLI_BINARY_NAME;
    let apply_supported = is_cli && manager.is_none();
    json!({
        "requires_user_confirmation": true,
        "apply_supported_by_this_command": apply_supported,
        "apply_command": apply_supported.then_some("meshy-dcc update apply --yes"),
        "staged_for_next_launch": true,
        // `update apply` restarts the local gateway unless told not to.
        "running_server_restarted": apply_supported,
        "managed_by_package_manager": manager,
    })
}

/// Build the envelope returned when a package manager owns the binary.
#[must_use]
pub fn package_managed_payload(marker: &PackageManagerMarker) -> Value {
    let payload = json!({
        "status": "blocked",
        "error": "managed_by_package_manager",
        "update_available": false,
        "binary_name": CLI_BINARY_NAME,
        "current_version": CLI_VERSION,
        "message": marker.blocked_message(),
        "package_manager": {
            "manager": marker.manager,
            "distribution": marker.distribution,
            "installed_version": marker.version,
            "marker": package_manager::MARKER_FILE_NAME,
        },
    });
    let mut payload = enrich_check_payload(
        payload,
        true,
        "live",
        unix_timestamp(),
        Some(&marker.manager),
    );
    payload["version_status"] = Value::String("managed_by_package_manager".into());
    payload
}

fn platform_target() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};
    use sha2::{Digest, Sha256};

    #[test]
    fn successful_checks_expose_agent_update_contract() {
        let payload = enrich_check_payload(
            json!({
                "update_available": true,
                "current_version": "0.20.22",
                "latest_version": "0.20.23",
                "binary_name": CLI_BINARY_NAME,
                "download_url": "https://example.invalid/meshy-dcc",
                "sha256": "a".repeat(64),
            }),
            true,
            "live",
            42,
            None,
        );

        assert_eq!(payload["version_status"], "update_available");
        assert_eq!(payload["check"]["source"], "live");
        assert_eq!(payload["check"]["checked_at_unix_secs"], 42);
        assert_eq!(payload["compatibility"]["status"], "eligible");
        assert_eq!(payload["update_policy"]["requires_user_confirmation"], true);
        assert_eq!(
            payload["update_policy"]["apply_command"],
            "meshy-dcc update apply --yes"
        );
        assert_eq!(payload["update_policy"]["running_server_restarted"], true);
    }

    #[test]
    fn package_managed_checks_disable_apply() {
        let marker = PackageManagerMarker {
            schema_version: package_manager::MARKER_SCHEMA_VERSION,
            distribution: "meshy-dcc".into(),
            manager: "pypi".into(),
            version: "0.20.34".into(),
            platform: "windows-x86_64".into(),
            binary: "meshy-dcc-bin.exe".into(),
        };

        let payload = package_managed_payload(&marker);

        assert_eq!(payload["status"], "blocked");
        assert_eq!(payload["error"], "managed_by_package_manager");
        assert_eq!(payload["version_status"], "managed_by_package_manager");
        assert_eq!(payload["update_available"], false);
        assert_eq!(payload["package_manager"]["manager"], "pypi");
        assert_eq!(payload["package_manager"]["installed_version"], "0.20.34");
        // Agents must not be told to run a command that will be refused.
        assert_eq!(
            payload["update_policy"]["apply_supported_by_this_command"],
            false
        );
        assert!(payload["update_policy"]["apply_command"].is_null());
        assert!(
            payload["message"]
                .as_str()
                .unwrap()
                .contains("package manager")
        );
    }

    #[test]
    fn failed_checks_are_structured_and_retry_sooner() {
        let payload = enrich_check_payload(
            json!({
                "status": "manifest_error",
                "error": "failed_to_fetch_update_manifest",
                "message": "offline",
                "update_available": false,
            }),
            false,
            "live",
            42,
            None,
        );

        assert_eq!(payload["version_status"], "check_failed");
        assert_eq!(
            payload["check"]["next_check_after_secs"],
            FAILURE_RETRY_INTERVAL_SECS
        );
        assert_eq!(payload["compatibility"]["status"], "unknown");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn apply_checked_update_and_server_stage_bind_to_explicit_executables() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let home_str = home.to_str().unwrap();
        let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
            ("HOME", Some(home_str)),
            ("XDG_DATA_HOME", Some(home_str)),
            ("APPDATA", Some(home_str)),
        ]);

        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_cli = bin_dir.join("meshy-dcc");
        let fake_server = bin_dir.join("meshy-dcc-server");
        std::fs::write(&fake_cli, b"old cli binary").unwrap();
        std::fs::write(&fake_server, b"old server binary").unwrap();

        let new_cli_bytes = b"new cli binary v99".to_vec();
        let new_server_bytes = b"new server binary v99".to_vec();
        let cli_sha: String = Sha256::digest(&new_cli_bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let server_sha: String = Sha256::digest(&new_server_bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();

        let app = Router::new()
            .route(
                "/cli.bin",
                get({
                    let bytes = new_cli_bytes.clone();
                    move || async move { bytes }
                }),
            )
            .route(
                "/server.bin",
                get({
                    let bytes = new_server_bytes.clone();
                    move || async move { bytes }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let cli_info = UpdateInfo {
            update_available: true,
            current_version: "0.2.9".into(),
            latest_version: "99.0.0".into(),
            download_url: Some(format!("http://{addr}/cli.bin")),
            sha256: Some(cli_sha),
            mirrors: Vec::new(),
            release_notes: None,
        };
        let cli_res = apply_checked_update(
            CLI_BINARY_NAME,
            Ok(cli_info),
            true,
            StageTarget::Explicit(Some(&fake_cli)),
        )
        .await
        .unwrap();
        assert_eq!(cli_res["status"], "staged");
        assert_eq!(cli_res["current_version"], "0.2.9");
        assert_eq!(cli_res["latest_version"], "99.0.0");
        assert!(meshy_dcc_updater::staged_update_pending(
            CLI_BINARY_NAME,
            &fake_cli
        ));
        assert!(
            meshy_dcc_updater::apply_staged_binary_update_for_build(
                CLI_BINARY_NAME,
                &fake_cli,
                "0.2.9",
            )
            .unwrap()
        );
        assert_eq!(std::fs::read(&fake_cli).unwrap(), new_cli_bytes);

        let server_info = UpdateInfo {
            update_available: true,
            current_version: "0.2.9".into(),
            latest_version: "99.0.0".into(),
            download_url: Some(format!("http://{addr}/server.bin")),
            sha256: Some(server_sha),
            mirrors: Vec::new(),
            release_notes: None,
        };
        let srv_res = stage_server_update_from_check(Ok(server_info), &fake_server).await;
        assert_eq!(srv_res["status"], "staged");
        assert_eq!(srv_res["current_version"], "0.2.9");
        assert_eq!(srv_res["latest_version"], "99.0.0");
        assert!(meshy_dcc_updater::staged_update_pending(
            SERVER_BINARY_NAME,
            &fake_server
        ));
        assert!(
            meshy_dcc_updater::apply_staged_binary_update_for_build(
                SERVER_BINARY_NAME,
                &fake_server,
                "0.2.9",
            )
            .unwrap()
        );
        assert_eq!(std::fs::read(&fake_server).unwrap(), new_server_bytes);

        server.abort();
    }

    #[test]
    fn parses_standard_binary_version_outputs() {
        assert_eq!(
            parse_binary_version_output("meshy-dcc 0.2.9\n"),
            Some("0.2.9".into())
        );
        assert_eq!(
            parse_binary_version_output("meshy-dcc-server 0.3.0-rc.1\r\n"),
            Some("0.3.0-rc.1".into())
        );
        assert_eq!(parse_binary_version_output("v1.2.3"), Some("1.2.3".into()));
        assert_eq!(parse_binary_version_output("meshy-dcc unknown"), None);
        assert_eq!(parse_binary_version_output(""), None);
    }

    #[tokio::test]
    async fn resolve_installed_binary_version_probes_sibling_with_leave_staged_env() {
        let dir = tempfile::tempdir().unwrap();
        let script = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let path = dir.path().join("meshy-dcc");
                std::fs::write(
                    &path,
                    "#!/bin/sh\nif [ \"$MESHY_DCC_LEAVE_STAGED_UPDATE\" != \"1\" ]; then exit 42; fi\necho \"meshy-dcc 0.2.9\"\n",
                )
                .unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
                path
            }
            #[cfg(windows)]
            {
                let path = dir.path().join("meshy-dcc.cmd");
                std::fs::write(
                    &path,
                    "@echo off\r\nif not \"%MESHY_DCC_LEAVE_STAGED_UPDATE%\"==\"1\" exit /b 42\r\necho meshy-dcc 0.2.9\r\n",
                )
                .unwrap();
                path
            }
        };

        let resolved = resolve_installed_binary_version(&script, "0.3.0")
            .await
            .unwrap();
        assert_eq!(resolved, "0.2.9");

        // Running executable resolves directly without spawning.
        let current = crate::current_exe::current_exe().unwrap();
        let self_ver = resolve_installed_binary_version(&current, "9.8.7")
            .await
            .unwrap();
        assert_eq!(self_ver, "9.8.7");
    }
}
