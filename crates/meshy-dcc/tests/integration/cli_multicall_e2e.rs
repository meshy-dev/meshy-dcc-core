use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

fn cli_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_meshy-dcc"))
}

fn link_or_copy_as_server(dir: &Path) -> std::path::PathBuf {
    let dest = dir.join(format!("meshy-dcc-server{}", std::env::consts::EXE_SUFFIX));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(cli_bin(), &dest).expect("symlink meshy-dcc-server");
    }
    #[cfg(not(unix))]
    {
        std::fs::copy(cli_bin(), &dest).expect("copy meshy-dcc-server");
    }
    dest
}

#[test]
fn multicall_explicit_subcommands_expose_server_help_and_catalog() {
    #[cfg(feature = "gateway")]
    for subcommand in ["serve", "server", "sidecar", "translate", "capture"] {
        let output = Command::new(cli_bin())
            .args([subcommand, "--help"])
            .output()
            .expect("run multicall subcommand --help");
        assert!(
            output.status.success(),
            "`meshy-dcc {subcommand} --help` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let output = Command::new(cli_bin())
        .args(["catalog", "search", "--query", "blender"])
        .output()
        .expect("run `meshy-dcc catalog search`");
    assert!(
        output.status.success(),
        "`meshy-dcc catalog search` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    assert!(
        stdout.contains("blender"),
        "expected blender in catalog search output: {stdout}"
    );
}

#[test]
fn multicall_argv0_dispatches_meshy_dcc_server_alias() {
    let dir = TempDir::new().unwrap();
    let server_alias = link_or_copy_as_server(dir.path());

    let version_out = Command::new(&server_alias)
        .arg("--version")
        .output()
        .expect("run meshy-dcc-server --version");
    #[cfg(feature = "gateway")]
    {
        assert!(
            version_out.status.success(),
            "meshy-dcc-server --version failed: {}",
            String::from_utf8_lossy(&version_out.stderr)
        );
        let stdout = String::from_utf8_lossy(&version_out.stdout);
        assert!(
            stdout.contains(env!("CARGO_PKG_VERSION")),
            "expected package version in output: {stdout}"
        );

        let help_out = Command::new(&server_alias)
            .arg("--help")
            .output()
            .expect("run meshy-dcc-server --help");
        assert!(
            help_out.status.success(),
            "meshy-dcc-server --help failed: {}",
            String::from_utf8_lossy(&help_out.stderr)
        );
        let help_stdout = String::from_utf8_lossy(&help_out.stdout);
        assert!(
            help_stdout.contains("sidecar") && help_stdout.contains("gateway"),
            "expected server subcommands in argv[0] dispatch help: {help_stdout}"
        );

        let catalog_out = Command::new(&server_alias)
            .args(["catalog", "search", "--query", "blender"])
            .output()
            .expect("run meshy-dcc-server catalog search");
        assert!(
            catalog_out.status.success(),
            "meshy-dcc-server catalog search failed: {}",
            String::from_utf8_lossy(&catalog_out.stderr)
        );
        let catalog_stdout = String::from_utf8_lossy(&catalog_out.stdout).to_ascii_lowercase();
        assert!(
            catalog_stdout.contains("blender"),
            "expected blender in meshy-dcc-server catalog output: {catalog_stdout}"
        );
    }

    #[cfg(not(feature = "gateway"))]
    {
        assert!(!version_out.status.success());
        let stderr = String::from_utf8_lossy(&version_out.stderr);
        assert!(
            stderr.contains("FEATURE_DISABLED") && stderr.contains("client-only"),
            "expected structured client-only refusal, got: {stderr}"
        );
    }
}

#[cfg(feature = "gateway")]
#[tokio::test]
async fn multicall_server_aliases_check_meshy_dcc_update_identity_for_symlink_and_hardlink() {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::{Json, Router, extract::Query, routing::get};
    use serde_json::json;

    let seen_binaries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_binaries);
    let app = Router::new().route(
        "/v1/update/check",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let seen = Arc::clone(&seen_clone);
            async move {
                let binary = params.get("binary").cloned().unwrap_or_default();
                let current = params
                    .get("current_version")
                    .cloned()
                    .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
                seen.lock().unwrap().push(binary);
                Json(json!({
                    "update_available": false,
                    "current_version": current,
                    "latest_version": env!("CARGO_PKG_VERSION"),
                }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = TempDir::new().unwrap();
    let sym_dir = dir.path().join("sym");
    let hard_dir = dir.path().join("hard");
    std::fs::create_dir_all(&sym_dir).unwrap();
    std::fs::create_dir_all(&hard_dir).unwrap();

    let server_name = format!("meshy-dcc-server{}", std::env::consts::EXE_SUFFIX);
    let sym_alias = link_or_copy_as_server(&sym_dir);
    let hard_alias = hard_dir.join(&server_name);
    // Hard-link on the same filesystem (or copy when TempDir is on another
    // mount — both leave `current_exe()` with stem `meshy-dcc-server`).
    if std::fs::hard_link(cli_bin(), &hard_alias).is_err() {
        std::fs::copy(cli_bin(), &hard_alias).expect("copy meshy-dcc-server");
    }

    for (label, alias) in [("symlink", sym_alias), ("hardlink", hard_alias)] {
        let output = tokio::task::spawn_blocking(move || {
            Command::new(&alias)
                .args(["update", "check"])
                .env("MESHY_DCC_GATEWAY_PORT", port.to_string())
                .env("MESHY_DCC_TELEMETRY", "0")
                .output()
                .expect("run meshy-dcc-server update check")
        })
        .await
        .unwrap();
        assert!(
            output.status.success(),
            "{label} alias `update check` failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    server.abort();
    assert_eq!(
        *seen_binaries.lock().unwrap(),
        vec!["meshy-dcc".to_string(), "meshy-dcc".to_string()],
        "both symlink and hardlink meshy-dcc-server aliases must query the meshy-dcc update entry"
    );
}

#[cfg(feature = "gateway")]
#[tokio::test]
async fn compat_alias_manifest_upgrades_dual_binary_install_and_restarts_gateway() {
    upgrade_with_server_sibling(false).await;
}

#[cfg(feature = "gateway")]
#[tokio::test]
async fn hard_linked_server_uses_one_update_and_still_runs_after_gateway_restart() {
    upgrade_with_server_sibling(true).await;
}

#[cfg(feature = "gateway")]
async fn upgrade_with_server_sibling(linked: bool) {
    use axum::{Json, Router, body::Body, http::header, response::IntoResponse, routing::get};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    let bytes = std::fs::read(cli_bin()).expect("read meshy-dcc binary");
    let sha256 = hex::encode(Sha256::digest(&bytes));
    let asset_bytes = std::sync::Arc::new(bytes);

    let asset_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let asset_port = asset_listener.local_addr().unwrap().port();
    let asset_url = format!("http://127.0.0.1:{asset_port}/meshy-dcc-asset");
    let entry = json!({
        "version": "99.0.0",
        "url": asset_url,
        "sha256": sha256,
        "release_notes": null,
    });
    let manifest = json!({
        "meshy-dcc": entry.clone(),
        "meshy-dcc-server": entry,
    });
    let manifest_clone = manifest.clone();
    let bytes_clone = std::sync::Arc::clone(&asset_bytes);
    let asset_app = Router::new()
        .route(
            "/manifest.json",
            get(move || {
                let payload = manifest_clone.clone();
                async move { Json(payload) }
            }),
        )
        .route(
            "/meshy-dcc-asset",
            get(move || {
                let data = std::sync::Arc::clone(&bytes_clone);
                async move {
                    (
                        [(header::CONTENT_TYPE, "application/octet-stream")],
                        Body::from(data.as_ref().clone()),
                    )
                        .into_response()
                }
            }),
        );
    let asset_server = tokio::spawn(async move {
        let _ = axum::serve(asset_listener, asset_app).await;
    });

    let root = TempDir::new().unwrap();
    let bin_dir = root.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let cli_copy = bin_dir.join(format!("meshy-dcc{}", std::env::consts::EXE_SUFFIX));
    let server_copy = bin_dir.join(format!("meshy-dcc-server{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(cli_bin(), &cli_copy).unwrap();
    if linked {
        std::fs::hard_link(&cli_copy, &server_copy).unwrap();
    } else {
        std::fs::copy(cli_bin(), &server_copy).unwrap();
    }

    let gw_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let manifest_url = format!("http://127.0.0.1:{asset_port}/manifest.json");
    let base_url = format!("http://127.0.0.1:{gw_port}");

    let make_cmd = |args: &[&str]| {
        let mut cmd = Command::new(&cli_copy);
        cmd.args(args)
            .env("HOME", root.path().join("home"))
            .env("USERPROFILE", root.path().join("home"))
            .env("APPDATA", root.path().join("appdata"))
            .env("LOCALAPPDATA", root.path().join("appdata"))
            .env("XDG_DATA_HOME", root.path().join("xdg-data"))
            .env("MESHY_DCC_DATA_DIR", root.path().join("data"))
            .env("MESHY_DCC_LOG_DIR", root.path().join("logs"))
            .env("MESHY_DCC_REGISTRY_DIR", root.path().join("registry"))
            .env(
                "MESHY_DCC_GATEWAY_ADMIN_DB",
                root.path().join("admin.sqlite"),
            )
            .env("MESHY_DCC_UPDATE_CACHE_DIR", root.path().join("cache"))
            .env("MESHY_DCC_GATEWAY_PORT", gw_port.to_string())
            .env("MESHY_DCC_BASE_URL", &base_url)
            .env("MESHY_DCC_UPDATE_MANIFEST_URL", &manifest_url)
            .env("MESHY_DCC_TELEMETRY", "0")
            .env("DO_NOT_TRACK", "1")
            .env("MESHY_DCC_NON_INTERACTIVE", "true")
            .env("MESHY_DCC_DISABLE_UPDATE_CHECK", "1")
            .env_remove("MESHY_DCC_GATEWAY_BIN")
            .env_remove("MESHY_DCC_GATEWAY_PROFILE")
            .env_remove("MESHY_DCC_LEAVE_STAGED_UPDATE");
        cmd
    };

    let start_out = tokio::task::spawn_blocking({
        let mut cmd = make_cmd(&["--output", "json", "gateway", "start"]);
        move || cmd.output().expect("start gateway")
    })
    .await
    .unwrap();
    assert!(
        start_out.status.success(),
        "gateway start failed: {}",
        String::from_utf8_lossy(&start_out.stderr)
    );

    // Check both meshy-dcc and legacy meshy-dcc-server manifest entries resolve identically.
    for binary in ["meshy-dcc", "meshy-dcc-server"] {
        let check_out = tokio::task::spawn_blocking({
            let mut cmd = make_cmd(&[
                "--output",
                "json",
                "update",
                "check",
                "--binary",
                binary,
                "--current-version",
                "0.3.0",
            ]);
            move || cmd.output().expect("update check")
        })
        .await
        .unwrap();
        assert!(
            check_out.status.success(),
            "update check for {binary} failed: {}",
            String::from_utf8_lossy(&check_out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&check_out.stdout).unwrap();
        assert_eq!(parsed["update_available"], true);
        assert_eq!(parsed["latest_version"], "99.0.0");
        assert_eq!(parsed["download_url"], asset_url);
        assert_eq!(parsed["sha256"], sha256);
    }

    // Only a separately installed server needs its own stage.
    let apply_out = tokio::task::spawn_blocking({
        let mut cmd = make_cmd(&[
            "--output",
            "json",
            "update",
            "apply",
            "--yes",
            "--no-restart",
        ]);
        move || cmd.output().expect("update apply")
    })
    .await
    .unwrap();
    let apply_stdout = String::from_utf8_lossy(&apply_out.stdout);
    let apply_stderr = String::from_utf8_lossy(&apply_out.stderr);
    assert!(
        apply_out.status.success(),
        "update apply failed: stdout={apply_stdout}\nstderr={apply_stderr}"
    );
    let apply_json: Value = serde_json::from_str(&apply_stdout).unwrap();
    assert_eq!(apply_json["status"], "staged");
    if linked {
        assert!(apply_json.get("server_update").is_none(), "{apply_json}");
    } else {
        assert_eq!(apply_json["server_update"]["status"], "staged");
    }

    // Restart the gateway and confirm both CLI, server alias, and gateway health stay operational.
    let restart_out = tokio::task::spawn_blocking({
        let mut cmd = make_cmd(&["--output", "json", "gateway", "restart"]);
        move || cmd.output().expect("gateway restart")
    })
    .await
    .unwrap();
    assert!(
        restart_out.status.success(),
        "gateway restart failed: {}",
        String::from_utf8_lossy(&restart_out.stderr)
    );

    let health = reqwest::get(format!("{base_url}/admin/api/health"))
        .await
        .expect("gateway health after restart")
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));

    let _ = tokio::task::spawn_blocking({
        let mut cmd = make_cmd(&["--output", "json", "gateway", "stop"]);
        move || cmd.output()
    })
    .await;
    asset_server.abort();

    assert_eq!(meshy_dcc_updater::is_server_alias(&server_copy), linked);
    let help = Command::new(&server_copy)
        .args(["sidecar", "--help"])
        .env("HOME", root.path().join("home"))
        .env("MESHY_DCC_TELEMETRY", "0")
        .output()
        .unwrap();
    assert!(help.status.success(), "{help:?}");
}
