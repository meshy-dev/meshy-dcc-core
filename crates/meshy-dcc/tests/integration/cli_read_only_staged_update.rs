//! Status reads and diagnosis leave a staged update for the next command that
//! acts, and so do the helpers they start: the background update check and an
//! auto-started gateway.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::json;

const CLI_STAGE: &str = "meshy-dcc";
const SERVER_STAGE: &str = "meshy-dcc-server";

struct Fixture {
    root: tempfile::TempDir,
    cli: PathBuf,
    server: Option<PathBuf>,
    update_root: PathBuf,
    catalog: PathBuf,
    port: u16,
}

impl Fixture {
    /// A copy of the CLI in its own directory, so nothing could ever replace
    /// the binary other tests run. With `server`, a second copy named
    /// `meshy-dcc-server` sits beside it, exercising explicit
    /// `MESHY_DCC_GATEWAY_BIN` + `argv[0]` multi-call compatibility.
    fn new(server: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_BIN_EXE_meshy-dcc"));
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cli = bin.join(source.file_name().unwrap());
        std::fs::copy(source, &cli).unwrap();
        let server_path = if server {
            let name = format!("meshy-dcc-server{}", std::env::consts::EXE_SUFFIX);
            let path = bin.join(name);
            std::fs::copy(source, &path).unwrap();
            Some(path)
        } else {
            None
        };
        #[cfg(target_os = "windows")]
        let update_root = root.path().join("appdata/update");
        #[cfg(target_os = "linux")]
        let update_root = root.path().join("xdg-data/meshy-dcc/update");
        #[cfg(target_os = "macos")]
        let update_root = root.path().join("home/Library/Application Support/update");
        let catalog = root.path().join("catalog.json");
        std::fs::write(
            &catalog,
            json!({"entries":[{
                "name":"fixture-adapter", "description":"fixture", "dcc":["fixture"],
                "tags":["adapter"], "version":"1", "policy":{"installation":"available"},
                "install":{"type":"host-package", "url":"https://example.invalid/fixture.zip",
                    "sha256":"a".repeat(64), "host":{"extract":true,
                        "project_steps":[["{package_dir}/installer", "{project}"]]}}
            }]})
            .to_string(),
        )
        .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let fixture = Self {
            root,
            cli,
            server: server_path,
            update_root,
            catalog,
            port,
        };
        fixture.stage(CLI_STAGE);
        fixture
    }

    /// A legacy unsigned stage: a process that applies staged updates for
    /// `binary` quarantines it, and nothing ever executes these bytes.
    fn stage(&self, binary: &str) {
        let staging = self.update_root.join(binary);
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("pending.marker"), "pending").unwrap();
        std::fs::write(
            staging.join("pending.bin"),
            "unsigned fixture; never executed",
        )
        .unwrap();
    }

    fn staged(&self, binary: &str) -> bool {
        let staging = self.update_root.join(binary);
        let marker = std::fs::read_to_string(staging.join("pending.marker"));
        let pending = std::fs::read_to_string(staging.join("pending.bin"));
        match (marker, pending) {
            (Ok(marker), Ok(pending)) => {
                assert_eq!(marker, "pending");
                assert_eq!(pending, "unsigned fixture; never executed");
                true
            }
            (Err(_), Err(_)) => false,
            other => panic!("{binary} staging half quarantined: {other:?}"),
        }
    }

    /// Whether anything tried to apply a staged `meshy-dcc-server` update for
    /// an installation: doing so takes a lock under `installations/`.
    fn server_update_attempted(&self) -> bool {
        self.update_root
            .join(SERVER_STAGE)
            .join("installations")
            .exists()
    }

    fn registry(&self) -> PathBuf {
        self.root.path().join("registry")
    }

    /// The gateway the registry's pidfile names.
    fn gateway_pid(&self) -> Option<u32> {
        pid_in(&self.registry().join("gateway.pid"))
    }

    fn update_cache(&self) -> PathBuf {
        self.root
            .path()
            .join("update-cache/meshy-dcc/update/cli-check.json")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with(args, &[], &[])
    }

    fn run_with(&self, args: &[&str], set: &[(&str, &str)], remove: &[&str]) -> Output {
        let root = self.root.path();
        let base_url = format!("http://127.0.0.1:{}", self.port);
        let mut command = Command::new(&self.cli);
        command
            .args(args)
            .env("HOME", root.join("home"))
            .env("USERPROFILE", root.join("home"))
            .env("APPDATA", root.join("appdata"))
            .env("LOCALAPPDATA", root.join("appdata"))
            .env("XDG_DATA_HOME", root.join("xdg-data"))
            .env("MESHY_DCC_DATA_DIR", root.join("data"))
            .env("MESHY_DCC_LOG_DIR", root.join("logs"))
            .env("MESHY_DCC_REGISTRY_DIR", root.join("registry"))
            .env("MESHY_DCC_GATEWAY_ADMIN_DB", root.join("admin.sqlite"))
            .env("MESHY_DCC_INSTALL_CACHE", root.join("install-cache.json"))
            .env("MESHY_DCC_UPDATE_CACHE_DIR", root.join("update-cache"))
            .env(
                "MESHY_DCC_MARKETPLACE_INSTALL_ROOT",
                root.join("marketplace"),
            )
            .env("MESHY_DCC_GATEWAY_PORT", self.port.to_string())
            .env("MESHY_DCC_BASE_URL", &base_url)
            .env("MESHY_DCC_GATEWAY_BIN", root.join("no-gateway-binary"))
            .env("MESHY_DCC_CLI_NO_AUTO_GATEWAY", "true")
            .env("MESHY_DCC_DISABLE_UPDATE_CHECK", "1")
            .env("MESHY_DCC_TELEMETRY", "0")
            .env("DO_NOT_TRACK", "1")
            .env("MESHY_DCC_NON_INTERACTIVE", "true")
            .env_remove("MESHY_DCC_GATEWAY_PROFILE")
            .env_remove("MESHY_DCC_PYTHON_EXECUTABLE")
            .env_remove("MESHY_DCC_LEAVE_STAGED_UPDATE")
            .env_remove("MESHY_DCC_FORCE_UPDATE_CHECK");
        for (name, value) in set {
            command.env(name, value);
        }
        for name in remove {
            if *name == "MESHY_DCC_GATEWAY_BIN"
                && let Some(ref server) = self.server
            {
                command.env("MESHY_DCC_GATEWAY_BIN", server);
            } else {
                command.env_remove(name);
            }
        }
        command.output().unwrap()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn pid_in(pidfile: &Path) -> Option<u32> {
    std::fs::read_to_string(pidfile).ok()?.trim().parse().ok()
}

const LEAVE_REQUEST: (&str, &str) = ("MESHY_DCC_LEAVE_STAGED_UPDATE", "1");
const AUTO_START: [&str; 2] = ["MESHY_DCC_CLI_NO_AUTO_GATEWAY", "MESHY_DCC_GATEWAY_BIN"];

#[cfg(not(feature = "gateway"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_only_update_refuses_before_touching_the_gateway_or_desktop_stages() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fixture = Fixture::new(true);
    fixture.stage(SERVER_STAGE);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&hits);
    let app = axum::Router::new().fallback(move || {
        count.fetch_add(1, Ordering::SeqCst);
        async { axum::Json(json!({"ok": true, "service": "meshy-dcc-gateway"})) }
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let version = fixture.run(&["--version"]);
    assert!(version.status.success(), "{}", stderr(&version));
    assert!(String::from_utf8_lossy(&version.stdout).contains("client-only"));
    assert!(
        fixture.staged(CLI_STAGE),
        "version consumed a desktop stage"
    );
    let search = fixture.run(&["catalog", "search", "--query", "blender"]);
    assert!(search.status.success(), "{}", stderr(&search));
    assert!(
        fixture.staged(CLI_STAGE),
        "a regular command consumed a desktop stage"
    );
    for action in [
        &["check"][..],
        &["check", "--binary", "meshy-dcc-server"],
        &["apply", "--yes"],
        &["apply", "--yes", "--no-restart"],
    ] {
        let mut args = vec!["--output", "json", "update"];
        args.extend_from_slice(action);
        let output = fixture.run_with(&args, &[("MESHY_DCC_BASE_URL", &base_url)], &AUTO_START);
        assert_eq!(
            output.status.code(),
            Some(3),
            "{args:?}: {}",
            stderr(&output)
        );
        let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(envelope["error"]["details"]["reason"], "feature_disabled");
        let message = envelope["error"]["message"].as_str().unwrap();
        assert!(message.contains("client-only") && message.contains("installation channel"));
        assert!(fixture.staged(CLI_STAGE) && fixture.staged(SERVER_STAGE));
        assert!(!fixture.server_update_attempted());
        assert!(!fixture.update_cache().exists());
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "{args:?} contacted the gateway"
        );
    }
    server.abort();
}

#[cfg(all(unix, not(feature = "gateway")))]
#[test]
fn client_only_update_directs_standalone_users_to_the_gateway_owner() {
    check_legacy_restart_guidance(false, false);
}

#[cfg(all(unix, not(feature = "gateway")))]
#[test]
fn client_only_update_can_restart_a_sibling_server() {
    check_legacy_restart_guidance(true, false);
}

#[cfg(all(unix, not(feature = "gateway")))]
#[test]
fn client_only_update_keeps_a_named_server_link_and_its_launch_settings() {
    check_legacy_restart_guidance(true, true);
}

#[cfg(all(unix, not(feature = "gateway")))]
fn check_legacy_restart_guidance(sibling: bool, linked: bool) {
    use meshy_dcc_transport::discovery::{
        file_registry::FileRegistry,
        types::{GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry},
    };

    let fixture = Fixture::new(false);
    let server = fixture.cli.with_file_name(SERVER_STAGE);
    if sibling {
        use std::os::unix::fs::PermissionsExt;
        let target = if linked {
            let versioned = server.with_file_name("versioned-server");
            std::os::unix::fs::symlink(&versioned, &server).unwrap();
            versioned
        } else {
            server.clone()
        };
        std::fs::write(&target, "#!/bin/sh\necho meshy-dcc-server 1.0.0\n").unwrap();
        std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let gateway = crate::support::spawn_gateway_fixture();
    let endpoint: std::net::SocketAddr = gateway
        .base_url
        .strip_prefix("http://")
        .unwrap()
        .parse()
        .unwrap();
    let temp = fixture.root.path();
    let legacy = FileRegistry::new(temp.join("meshy-dcc-registry")).unwrap();
    let mut sentinel = ServiceEntry::new(
        GATEWAY_SENTINEL_DCC_TYPE,
        endpoint.ip().to_string(),
        endpoint.port(),
    );
    sentinel.pid = Some(std::process::id());
    legacy.register(sentinel).unwrap();
    if linked {
        let manifest = meshy_dcc_gateway_ensure::launch_manifest_path(
            &temp.join("meshy-dcc-registry"),
            endpoint.port(),
        );
        std::fs::write(
            manifest,
            json!({
                "pid": std::process::id(), "port": endpoint.port(), "host": endpoint.ip(),
                "remote_host": "127.0.0.1", "remote_port": 51977, "gateway_idle_timeout_secs": 45
            })
            .to_string(),
        )
        .unwrap();
    }

    let list = |format| {
        fixture.run_with(
            &["--output", format, "list"],
            &[
                ("MESHY_DCC_BASE_URL", &gateway.base_url),
                ("TMPDIR", temp.to_str().unwrap()),
                ("MESHY_DCC_GATEWAY_REMOTE_HOST", "127.0.0.1"),
                ("MESHY_DCC_GATEWAY_REMOTE_PORT", "51978"),
            ],
            &[
                "MESHY_DCC_CLI_NO_AUTO_GATEWAY",
                "MESHY_DCC_REGISTRY_DIR",
                "MESHY_DCC_GATEWAY_BIN",
            ],
        )
    };
    let output = list("json");
    let human = list("human");
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(output.status.success(), "{}", stderr(&output));
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let notice = &response["gateway_restart_pending"];
    assert_eq!(notice["reason"], "legacy_registry_gateway", "{response}");
    let message = notice["message"].as_str().unwrap();
    assert!(stderr(&human).contains(message), "{}", stderr(&human));
    if sibling {
        let restart = notice["restart_command"].as_str().unwrap();
        assert!(restart.contains("gateway restart"));
        assert!(restart.contains(&format!("--port {}", endpoint.port())));
        assert!(
            restart.contains(server.file_name().unwrap().to_str().unwrap()),
            "{restart}"
        );
        let remote_port = if linked { 51977 } else { 51978 };
        assert!(
            restart.contains(&format!("--remote-port {remote_port}")),
            "{restart}"
        );
        assert!(restart.contains("--remote-host '127.0.0.1'"), "{restart}");
        assert!(message.contains(restart));
    } else {
        assert!(notice.get("restart_command").is_none(), "{notice}");
        assert!(!message.contains("gateway restart"));
        assert!(message.contains("desktop installation"));
        assert!(message.contains("original installation channel"));
    }
    assert!(response.get("cli_update").is_none());
    assert!(fixture.staged(CLI_STAGE));
}

#[cfg(not(feature = "gateway"))]
#[test]
fn client_only_update_rejects_another_client_before_stopping_the_gateway() {
    let fixture = Fixture::new(false);
    let gateway = crate::support::spawn_gateway_fixture();
    let other = fixture
        .cli
        .with_file_name(format!("other-client{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(&fixture.cli, &other).unwrap();
    let output = fixture.run_with(
        &[
            "--output",
            "json",
            "gateway",
            "restart",
            "--gateway-bin",
            other.to_str().unwrap(),
        ],
        &[("MESHY_DCC_BASE_URL", &gateway.base_url)],
        &[],
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("cannot run gateway mode"),
        "{}",
        stderr(&output)
    );
    assert!(fixture.staged(CLI_STAGE));
}

#[cfg(all(unix, not(feature = "gateway")))]
#[test]
fn client_only_update_leaves_an_older_desktop_stage_when_restart_is_refused() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new(false);
    let gateway = crate::support::spawn_gateway_fixture();
    let endpoint: std::net::SocketAddr = gateway
        .base_url
        .trim_start_matches("http://")
        .parse()
        .unwrap();
    let desktop = fixture.cli.with_file_name("older-desktop");
    // Older desktops honour the inherited request for --version, but
    // quarantine legacy stages before displaying help.
    std::fs::write(
        &desktop,
        r#"#!/bin/sh
case "$(uname -s)" in
    Darwin) root="$HOME/Library/Application Support" ;;
    *) root="$XDG_DATA_HOME/meshy-dcc" ;;
esac
stage="$root/update/meshy-dcc"
if [ -f "$stage/pending.marker" ]; then
    mv "$stage" "$stage.quarantined"
fi
echo '--host --port --remote-host --remote-port --gateway-idle-timeout-secs'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&desktop, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = fixture.run_with(
        &[
            "--output",
            "json",
            "gateway",
            "restart",
            "--port",
            &endpoint.port().to_string(),
            "--gateway-bin",
            desktop.to_str().unwrap(),
        ],
        &[],
        &[],
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("refusing to stop healthy gateway"),
        "{}",
        stderr(&output)
    );
    assert!(
        fixture.staged(CLI_STAGE),
        "the probe consumed the desktop stage"
    );
}

#[cfg(not(feature = "gateway"))]
#[test]
fn client_only_update_skips_desktop_notices_and_background_refresh_on_remote_health() {
    let fixture = Fixture::new(false);
    let gateway = crate::support::spawn_gateway_fixture();
    let health = |just_applied| {
        let output = fixture.run_with(
            &["--output", "json", "health"],
            &[
                ("MESHY_DCC_BASE_URL", &gateway.base_url),
                ("MESHY_DCC_FORCE_UPDATE_CHECK", "1"),
                ("MESHY_DCC_UPDATE_JUST_APPLIED", just_applied),
            ],
            &[
                "MESHY_DCC_DISABLE_UPDATE_CHECK",
                "MESHY_DCC_UPDATE_BACKGROUND",
            ],
        );
        assert!(output.status.success(), "{}", stderr(&output));
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["ok"], true);
        assert!(response.get("cli_update").is_none(), "{response}");
        assert!(!stderr(&output).contains("update apply"));
        assert!(fixture.staged(CLI_STAGE));
    };

    let cache = fixture.update_cache();
    health("0");
    // A refresh reserves the lock synchronously, before starting a helper.
    assert!(!cache.parent().unwrap().exists());

    let cached = json!({
        "schema_version": 1,
        "binary_name": "meshy-dcc",
        "current_version": meshy_dcc_updater::meshy_release::PRODUCT_VERSION,
        "checked_at_unix_secs": std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        "successful": true,
        "payload": { "update_available": true, "version_status": "update_available", "latest_version": "99.0.0" }
    }).to_string();
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, &cached).unwrap();
    health("0");
    health("1");
    assert_eq!(std::fs::read_to_string(cache).unwrap(), cached);
}

#[cfg(unix)]
#[test]
fn local_list_reads_an_unwritable_registry_without_starting_a_gateway() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new(false);
    let registry = fixture.registry();
    std::fs::create_dir(&registry).unwrap();
    std::fs::write(registry.join("services.json"), "[]").unwrap();
    let original = std::fs::metadata(&registry).unwrap().permissions();
    std::fs::set_permissions(
        &registry,
        std::fs::Permissions::from_mode(original.mode() & !0o222),
    )
    .unwrap();
    let output = fixture.run_with(
        &["--gateway", "local", "--output", "json", "list"],
        &[],
        &AUTO_START,
    );
    std::fs::set_permissions(&registry, original).unwrap();

    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["read_only"], true, "{result}");
    assert_eq!(result["evicted"], 0, "{result}");
    assert!(fixture.gateway_pid().is_none());
    assert!(!registry.join("gateway-launch.lock").exists());
}

fn kill(pid: u32) {
    #[cfg(unix)]
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status();
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .status();
}

/// Whether `name` was in `pid`'s environment when it started; `None` where
/// this platform cannot tell.
fn started_with(pid: u32, name: &str) -> Option<bool> {
    let prefix = format!("{name}=");
    if Path::new("/proc").join(pid.to_string()).exists() {
        let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        return Some(
            environ
                .split(|byte| *byte == 0)
                .any(|entry| entry.starts_with(prefix.as_bytes())),
        );
    }
    if cfg!(target_os = "macos") {
        let output = Command::new("ps")
            .args(["eww", "-o", "command=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        return Some(
            text.split_whitespace()
                .any(|word| word.starts_with(&prefix)),
        );
    }
    None
}

/// Wait until `pidfile` names a live process other than `previous` and the
/// fixture's port answers.
fn wait_for_daemon(fixture: &Fixture, pidfile: &Path, previous: Option<u32>) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(pid) = pid_in(pidfile).filter(|pid| Some(*pid) != previous)
            && std::net::TcpStream::connect(("127.0.0.1", fixture.port)).is_ok()
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "the gateway daemon did not come up"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn read_only_commands_leave_a_staged_update_for_the_next_command() {
    let fixture = Fixture::new(false);
    let catalog = fixture.catalog.to_str().unwrap();
    let port = fixture.port.to_string();
    for args in [
        vec!["--output", "json", "doctor", "--gateway-port", &port],
        vec!["--output", "json", "--gateway", "local", "list"],
        vec!["--output", "json", "dcc-types", "--catalog", catalog],
        vec!["--output", "json", "health"],
        vec!["--output", "json", "gateway", "status"],
        vec!["--output", "json", "gateway", "daemon", "status"],
    ] {
        // `health` fails here (no gateway runs); the staged update must stay either way.
        let output = fixture.run(&args);
        assert!(
            fixture.staged(CLI_STAGE),
            "{args:?} applied the staged update; stderr: {}",
            stderr(&output)
        );
    }

    // Without a server beside the CLI, doctor probes the CLI itself with
    // `--version`; the probe leaves the stage too.
    let output = fixture.run_with(
        &["--output", "json", "doctor", "--gateway-port", &port],
        &[],
        &["MESHY_DCC_GATEWAY_BIN"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["server_binary"]["source"], "cli");
    assert!(report["server_binary"]["version"].is_string(), "{report}");
    assert!(
        fixture.staged(CLI_STAGE),
        "the version probe applied the stage"
    );

    // Commands that act still apply it, before they fail for want of a
    // gateway, and so they do when they inherited a status command's request
    // (a gateway runs `gateway restart` for its update button, say).
    for inherited in [false, true] {
        let request: &[(&str, &str)] = if inherited {
            &[("MESHY_DCC_LEAVE_STAGED_UPDATE", "1")]
        } else {
            &[]
        };
        for args in [
            vec!["call", "blender.abcd1234.inspect", "--json", "{}"],
            vec!["install", "--dcc-type", "fixture", "--catalog", catalog],
        ] {
            let output = fixture.run_with(&args, request, &[]);
            assert!(
                !fixture.staged(CLI_STAGE),
                "{args:?} (inherited request: {inherited}) left the staged update; stderr: {}",
                stderr(&output)
            );
            fixture.stage(CLI_STAGE);
        }
    }
}

/// With automatic checks on, as in a release build, a command whose update
/// cache is missing starts `meshy-dcc update check` in the background. One a
/// read-only command started only refreshes the cache.
#[test]
fn the_background_update_check_of_a_read_only_command_leaves_the_stage() {
    let fixture = Fixture::new(false);
    let catalog = fixture.catalog.to_str().unwrap();
    let port = fixture.port.to_string();
    let checks_on = [("MESHY_DCC_FORCE_UPDATE_CHECK", "1")];
    let keep_checks = ["MESHY_DCC_DISABLE_UPDATE_CHECK"];
    let cache = fixture.update_cache();
    let lock = cache.with_extension("lock");
    for args in [
        vec!["--output", "json", "doctor", "--gateway-port", &port],
        vec!["--output", "json", "--gateway", "local", "list"],
        vec!["--output", "json", "dcc-types", "--catalog", catalog],
        vec!["--output", "json", "gateway", "status"],
        vec!["--output", "json", "gateway", "daemon", "status"],
    ] {
        let _ = std::fs::remove_file(&cache);
        let _ = std::fs::remove_file(&lock);
        let output = fixture.run_with(&args, &checks_on, &keep_checks);
        // The check fails (no gateway) and records that; it applied any
        // staged update first, at start-up, if it was going to.
        let deadline = Instant::now() + Duration::from_secs(60);
        while !cache.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            cache.exists(),
            "{args:?} started no background update check; stderr: {}",
            stderr(&output)
        );
        assert!(
            fixture.staged(CLI_STAGE),
            "the background check of {args:?} applied the staged update"
        );
    }

    let output = fixture.run_with(
        &["call", "blender.abcd1234.inspect", "--json", "{}"],
        &checks_on,
        &keep_checks,
    );
    assert!(
        !fixture.staged(CLI_STAGE),
        "call left the staged update; stderr: {}",
        stderr(&output)
    );
}

/// Stops the auto-started gateway even when an assertion fails.
struct GatewayStop<'a>(&'a Fixture);

impl Drop for GatewayStop<'_> {
    fn drop(&mut self) {
        let _ = self.0.run(&["--output", "json", "gateway", "stop"]);
    }
}

fn assert_auto_started_gateway_leaves_the_stage(server: bool) {
    let fixture = Fixture::new(server);
    fixture.stage(SERVER_STAGE);
    let _stop = GatewayStop(&fixture);
    let auto_start = ["MESHY_DCC_CLI_NO_AUTO_GATEWAY", "MESHY_DCC_GATEWAY_BIN"];

    for args in [
        vec!["--output", "json", "list"],
        vec!["--output", "json", "health"],
    ] {
        let output = fixture.run_with(&args, &[], &auto_start);
        assert!(
            output.status.success(),
            "{args:?} failed; stderr: {}",
            stderr(&output)
        );
        assert!(
            fixture.staged(CLI_STAGE),
            "{args:?} or its gateway applied the CLI stage; stderr: {}",
            stderr(&output)
        );
        assert!(
            !fixture.server_update_attempted(),
            "{args:?} applied the server stage before starting the gateway"
        );
    }
    assert!(fixture.staged(SERVER_STAGE));

    // `gateway start` acts: the CLI applies its stage and, before starting
    // the gateway, the server's, even with an inherited request, as when the
    // gateway's own update button runs it. (`gateway stop` acts too, so stage
    // again.)
    fixture.run(&["--output", "json", "gateway", "stop"]);
    fixture.stage(CLI_STAGE);
    let output = fixture.run_with(
        &["--output", "json", "gateway", "start"],
        &[("MESHY_DCC_LEAVE_STAGED_UPDATE", "1")],
        &auto_start,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!fixture.staged(CLI_STAGE), "{}", stderr(&output));
    assert_eq!(fixture.server_update_attempted(), server);
}

#[test]
fn a_gateway_started_by_a_read_only_command_leaves_both_stages() {
    assert_auto_started_gateway_leaves_the_stage(true);
}

#[test]
fn the_cli_as_gateway_started_by_a_read_only_command_leaves_the_stage() {
    assert_auto_started_gateway_leaves_the_stage(false);
}

/// Stops a `gateway --daemon` process even when an assertion fails.
struct DaemonStop(PathBuf);

impl Drop for DaemonStop {
    fn drop(&mut self) {
        if let Some(pid) = pid_in(&self.0) {
            kill(pid);
        }
    }
}

/// `gateway --daemon` and `--restart` hand over to a new process. Started with
/// a status command's request, they honour it themselves, but the process they
/// hand over to never inherits it and applies the CLI's update.
#[test]
fn the_successor_of_a_requested_cli_gateway_applies_the_update() {
    let fixture = Fixture::new(false);
    let pidfile = fixture.root.path().join("daemon.pid");
    let _stop = DaemonStop(pidfile.clone());
    let port = fixture.port.to_string();
    let registry = fixture.registry();
    let daemon = [
        "gateway",
        "--port",
        &port,
        "--registry-dir",
        registry.to_str().unwrap(),
        "--pidfile",
        pidfile.to_str().unwrap(),
        "--daemon",
    ];

    let output = fixture.run_with(&daemon, &[LEAVE_REQUEST], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    let first = wait_for_daemon(&fixture, &pidfile, None);
    assert!(
        !fixture.staged(CLI_STAGE),
        "the daemon inherited the request and left the CLI's update"
    );
    assert_ne!(started_with(first, LEAVE_REQUEST.0), Some(true));

    fixture.stage(CLI_STAGE);
    let restart = [&daemon[..], &["--restart"]].concat();
    let output = fixture.run_with(&restart, &[LEAVE_REQUEST], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    let second = wait_for_daemon(&fixture, &pidfile, Some(first));
    assert!(
        !fixture.staged(CLI_STAGE),
        "the restarted gateway inherited the request and left the CLI's update"
    );
    assert_ne!(started_with(second, LEAVE_REQUEST.0), Some(true));
}

/// A DCC host that a gateway started by `list` launches never sees the
/// request, so a gateway that host rebuilds applies its update.
#[cfg(unix)]
#[test]
fn a_host_launched_by_a_requested_gateway_does_not_inherit_the_request() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new(false);
    let _stop = GatewayStop(&fixture);
    let root = fixture.root.path();
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let recorded = root.join("host-environment.txt");
    let host = root.join("fake-host.sh");
    std::fs::write(
        &host,
        "#!/bin/sh\nenv > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o755)).unwrap();
    let plans = fixture.registry().join("launch-plans");
    std::fs::create_dir_all(&plans).unwrap();
    std::fs::write(
        plans.join("fakehost.json"),
        json!({
            "schema_version": 1, "dcc_type": "fakehost", "executable": host,
            "argv": [host, recorded], "cwd": project, "env": {}, "source": "explicit",
        })
        .to_string(),
    )
    .unwrap();

    // `list` starts the gateway (the CLI itself here) with the request.
    let output = fixture.run_with(&["--output", "json", "list"], &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));

    let url = format!("http://127.0.0.1:{}/mcp", fixture.port);
    let client = reqwest::blocking::Client::new();
    let post = |session: Option<&str>, body: serde_json::Value| {
        let mut request = client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18")
            .body(body.to_string());
        if let Some(session) = session {
            request = request.header("Mcp-Session-Id", session);
        }
        request.send().unwrap()
    };
    let initialized = post(
        None,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"staged-update-test","version":"0"}}}),
    );
    let session = initialized.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    post(
        Some(&session),
        json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
    );
    let started = post(
        Some(&session),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"lifecycle","arguments":{"action":"start","dcc_type":"fakehost",
            "project":project,"request_id":"staged-update-host","timeout_ms":5000}}}),
    )
    .text()
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    while !recorded.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let environment = std::fs::read_to_string(&recorded)
        .unwrap_or_else(|_| panic!("the host never ran; lifecycle start answered {started}"));
    assert!(
        environment.contains("MESHY_DCC_REGISTRY_DIR="),
        "{environment}"
    );
    assert!(
        !environment
            .lines()
            .any(|line| line.starts_with("MESHY_DCC_LEAVE_STAGED_UPDATE=")),
        "the host inherited the request: {environment}"
    );
}

/// `list` leaves the gateway on its old release; the next command that acts
/// finds it idle and restarts it, so the server's update applies with the
/// CLI's.
#[test]
fn the_next_command_that_acts_restarts_an_idle_gateway_left_on_its_old_release() {
    let fixture = Fixture::new(true);
    fixture.stage(SERVER_STAGE);
    let _stop = GatewayStop(&fixture);
    let output = fixture.run_with(&["--output", "json", "list"], &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    let first = fixture.gateway_pid().unwrap();
    assert!(fixture.staged(CLI_STAGE) && !fixture.server_update_attempted());

    let search = ["--output", "json", "search", "--query", "sphere"];
    let output = fixture.run_with(&search, &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("restarting the idle gateway"),
        "{}",
        stderr(&output)
    );
    let second = fixture.gateway_pid().unwrap();
    assert_ne!(first, second, "the gateway was not restarted");
    assert!(!fixture.staged(CLI_STAGE));
    assert!(
        fixture.server_update_attempted(),
        "the server's update was not applied before the restart"
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report.get("gateway_restart_pending").is_none(), "{report}");

    // The new gateway was started by a command that acts: nothing more to do.
    let output = fixture.run_with(&search, &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fixture.gateway_pid(), Some(second));
}

#[test]
fn automatic_restart_keeps_the_staged_server_installation() {
    use sha2::{Digest, Sha256};

    let fixture = Fixture::new(true);
    let _stop = GatewayStop(&fixture);
    let custom_dir = fixture.root.path().join("custom");
    std::fs::create_dir(&custom_dir).unwrap();
    let name = format!("{SERVER_STAGE}{}", std::env::consts::EXE_SUFFIX);
    let custom = custom_dir.join(&name);
    std::fs::copy(&fixture.cli, &custom).unwrap();
    let path = custom.canonicalize().unwrap();
    let path_key = path.to_string_lossy();
    let path_key = if cfg!(windows) {
        path_key.to_ascii_lowercase().into()
    } else {
        path_key
    };
    let installation_id = hex::encode(Sha256::digest(path_key.as_bytes()));
    let installation = fixture
        .update_root
        .join(SERVER_STAGE)
        .join("installations")
        .join(installation_id);
    // Only the stage directory's presence is used by preflight.
    let pending = installation.join("pending-set");
    std::fs::create_dir_all(&pending).unwrap();

    let override_args = ["--auto-gateway-bin", custom.to_str().unwrap()];
    let list = [&override_args[..], &["--output", "json", "list"]].concat();
    let output = fixture.run_with(&list, &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    let first = fixture.gateway_pid().unwrap();

    let search = ["--output", "json", "search", "--query", "sphere"];
    let output = fixture.run_with(&search, &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fixture.gateway_pid(), Some(first));
    assert!(pending.is_dir());
    assert!(!installation.join("transaction.lock").exists());

    let same_server = [&override_args[..], &search].concat();
    let output = fixture.run_with(&same_server, &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_ne!(fixture.gateway_pid().unwrap(), first);
    assert!(installation.join("transaction.lock").is_file());
    let manifest = fixture
        .registry()
        .join(format!("gateway-autolaunch-{}.json", fixture.port));
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
    let launched = Path::new(manifest["executable"].as_str().unwrap());
    assert_eq!(launched.canonicalize().unwrap(), path);
}

#[cfg(unix)]
#[test]
fn a_named_server_symlink_applies_the_stage_bound_to_its_versioned_target() {
    assert_server_symlink_applies_stage(SERVER_STAGE, "meshy-dcc-server-0.3.0");
}

#[cfg(unix)]
#[test]
fn a_server_alias_applies_the_stage_bound_to_its_standard_named_target() {
    assert_server_symlink_applies_stage("gateway-current", SERVER_STAGE);
}

#[cfg(unix)]
fn assert_server_symlink_applies_stage(link_name: &str, target_name: &str) {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use sha2::{Digest, Sha256};

    // Stage in a child process so the updater sees only this installation's data directory.
    const STAGE_LINK: &str = "MESHY_DCC_TEST_STAGE_SERVER_LINK";
    const TEST: &str = "cli_read_only_staged_update::a_named_server_symlink_applies_the_stage_bound_to_its_versioned_target";
    if let Some(link) = std::env::var_os(STAGE_LINK).map(PathBuf::from) {
        let replacement = link.with_file_name("replacement");
        let digest = hex::encode(Sha256::digest(std::fs::read(&replacement).unwrap()));
        meshy_dcc_updater::stage_verified_binary_update_for(
            SERVER_STAGE,
            &link,
            &replacement,
            &digest,
        )
        .unwrap();
        assert!(meshy_dcc_updater::staged_update_pending(
            SERVER_STAGE,
            &link.canonicalize().unwrap(),
        ));
        return;
    }

    let fixture = Fixture::new(false);
    let _stop = GatewayStop(&fixture);
    let root = fixture.root.path();
    let link = root.join(link_name);
    let target = root.join(target_name);
    let replacement = root.join("replacement");
    let launched = target.with_extension("launched");
    std::fs::write(
        &target,
        "#!/bin/sh\nprintf 'old gateway\\n' >> \"$MESHY_DCC_TEST_LAUNCH_MARKER\"\nexec \"$MESHY_DCC_TEST_CLI\" \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
    symlink(&target, &link).unwrap();
    std::fs::copy(&fixture.cli, &replacement).unwrap();

    let stage = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST])
        .env(STAGE_LINK, &link)
        .env("HOME", root.join("home"))
        .env("XDG_DATA_HOME", root.join("xdg-data"))
        .output()
        .unwrap();
    assert!(stage.status.success(), "{:?}", stage);

    let bin_arg = ["--auto-gateway-bin", link.to_str().unwrap()];
    let list = [&bin_arg[..], &["list"]].concat();
    let env = [
        ("MESHY_DCC_TEST_CLI", fixture.cli.to_str().unwrap()),
        ("MESHY_DCC_TEST_LAUNCH_MARKER", launched.to_str().unwrap()),
    ];
    let output = fixture.run_with(&list, &env, &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    let first = fixture.gateway_pid().unwrap();
    assert_eq!(std::fs::read_to_string(&launched).unwrap(), "old gateway\n");

    let search = [&bin_arg[..], &["search", "--query", "sphere"]].concat();
    let output = fixture.run_with(&search, &env, &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("restarting the idle gateway"));
    assert_ne!(fixture.gateway_pid().unwrap(), first);
    assert_eq!(
        Sha256::digest(std::fs::read(&target).unwrap()),
        Sha256::digest(std::fs::read(replacement).unwrap())
    );
    assert!(std::fs::symlink_metadata(link).unwrap().is_symlink());
    assert_eq!(std::fs::read_to_string(launched).unwrap(), "old gateway\n");
}

/// With a DCC backend connected the gateway is not idle: the command does not
/// interrupt it and only says that a server update is waiting.
#[test]
fn a_busy_gateway_left_on_its_old_release_is_not_interrupted() {
    let fixture = Fixture::new(true);
    fixture.stage(SERVER_STAGE);
    let _stop = GatewayStop(&fixture);
    let output = fixture.run_with(&["--output", "json", "list"], &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    let first = fixture.gateway_pid().unwrap();
    let registry =
        meshy_dcc_transport::discovery::file_registry::FileRegistry::new(fixture.registry())
            .unwrap();
    let mut backend = meshy_dcc_transport::discovery::types::ServiceEntry::new(
        "maya",
        "127.0.0.1",
        fixture.port.wrapping_add(1),
    );
    backend.pid = Some(std::process::id());
    registry.register(backend).unwrap();

    let output = fixture.run_with(&["--output", "json", "gateway", "start"], &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fixture.gateway_pid(),
        Some(first),
        "a busy gateway was restarted"
    );
    assert!(!fixture.server_update_attempted());
    assert!(
        stderr(&output).contains("meshy-dcc gateway restart"),
        "{}",
        stderr(&output)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["gateway_restart_pending"]["status"], "pending_restart",
        "{report}"
    );
    assert_eq!(report["gateway_restart_pending"]["reason"], "gateway_busy");
    assert_eq!(
        report["gateway_restart_pending"]["restart_command"],
        "meshy-dcc gateway restart"
    );
    drop(registry);
}

/// The launch record and the pidfile name a PID that may since belong to
/// another program. Only the process that holds the gateway's registry
/// sentinel is ever stopped.
#[cfg(unix)]
#[test]
fn a_process_that_is_not_the_gateway_is_never_stopped() {
    assert_bystander_is_not_stopped(false);
}

#[cfg(unix)]
#[test]
fn a_gateway_row_without_a_lock_cannot_authorize_stopping_a_process() {
    assert_bystander_is_not_stopped(true);
}

#[cfg(unix)]
fn assert_bystander_is_not_stopped(add_unlocked_row: bool) {
    use meshy_dcc_transport::discovery::types::{GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry};

    let fixture = Fixture::new(true);
    fixture.stage(SERVER_STAGE);
    let _stop = GatewayStop(&fixture);
    let output = fixture.run_with(&["--output", "json", "list"], &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    let first = fixture.gateway_pid().unwrap();

    let mut bystander = Command::new("sleep").arg("60").spawn().unwrap();
    let manifest_path = fixture
        .registry()
        .join(format!("gateway-autolaunch-{}.json", fixture.port));
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest["pid"] = json!(bystander.id());
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let pidfile = fixture.registry().join("gateway.pid");
    std::fs::write(&pidfile, bystander.id().to_string()).unwrap();
    if add_unlocked_row {
        let path = fixture.registry().join("services.json");
        let mut rows: Vec<ServiceEntry> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut unlocked = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", fixture.port);
        unlocked.pid = Some(bystander.id());
        unlocked
            .metadata
            .insert("gateway_process_pid".into(), bystander.id().to_string());
        rows.push(unlocked);
        std::fs::write(&path, serde_json::to_vec(&rows).unwrap()).unwrap();
    }

    let output = fixture.run_with(
        &["--output", "json", "search", "--query", "sphere"],
        &[],
        &AUTO_START,
    );
    // Give a stop signal time to land before looking.
    std::thread::sleep(Duration::from_millis(500));
    let bystander_alive = bystander.try_wait().unwrap().is_none();
    std::fs::write(&pidfile, first.to_string()).unwrap();
    let _ = bystander.kill();
    let _ = bystander.wait();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(bystander_alive, "another process was stopped");
    assert!(
        !stderr(&output).contains("restarting"),
        "{}",
        stderr(&output)
    );
    assert_eq!(fixture.gateway_pid(), Some(first));
}

#[cfg(unix)]
#[tokio::test]
async fn an_in_flight_admin_write_keeps_the_gateway_busy_until_it_finishes() {
    use axum::{Json, Router, http::StatusCode, routing::post};
    use std::sync::{Arc, Mutex};
    use tokio::sync::oneshot;

    let fixture = Fixture::new(true);
    fixture.stage(SERVER_STAGE);

    // Hold the report intake response open until the test releases it so the
    // gateway keeps `pending_admin_writes == 1` across the `gateway start` probe.
    let (started_tx, started_rx) = oneshot::channel::<()>();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    let intake_router = Router::new().route(
        "/report",
        post(move |_body: Json<serde_json::Value>| {
            let started_tx = started_tx.clone();
            let release_rx = release_rx.clone();
            async move {
                let tx = started_tx.lock().unwrap().take();
                if let Some(tx) = tx {
                    let _ = tx.send(());
                }
                let rx = release_rx.lock().unwrap().take();
                if let Some(rx) = rx {
                    let _ = tokio::time::timeout(Duration::from_secs(20), rx).await;
                }
                (
                    StatusCode::ACCEPTED,
                    Json(json!({"report_id": "busy-check-1"})),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let intake_url = format!("http://{}/report", listener.local_addr().unwrap());
    let intake_task =
        tokio::spawn(async move { axum::serve(listener, intake_router).await.unwrap() });

    let result = tokio::task::spawn_blocking(move || {
        let _stop = GatewayStop(&fixture);
        let output = fixture.run_with(
            &["--output", "json", "list"],
            &[("MESHY_DCC_REPORT_URL", intake_url.as_str())],
            &AUTO_START,
        );
        assert!(output.status.success(), "{}", stderr(&output));
        let first = fixture.gateway_pid().unwrap();
        let base = format!("http://127.0.0.1:{}", fixture.port);
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(25))
            .build()
            .unwrap();
        let activity = || -> serde_json::Value {
            client
                .get(format!("{base}/v1/activity"))
                .send()
                .unwrap()
                .json()
                .unwrap()
        };
        client
            .get(format!("{base}/admin/api/health"))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(activity()["state"], "idle");
        let report = {
            let client = client.clone();
            let url = format!("{base}/admin/api/report");
            std::thread::spawn(move || {
                client
                    .post(url)
                    .json(&json!({"summary": "busy check", "send": true}))
                    .send()
            })
        };
        started_rx
            .blocking_recv()
            .expect("the in-process report write did not reach the mock intake");
        let during = activity();
        let output = fixture.run_with(&["--output", "json", "gateway", "start"], &[], &AUTO_START);
        let after = fixture.gateway_pid();
        let _ = release_tx.send(());
        let sent = report.join().unwrap();

        assert_eq!(
            after,
            Some(first),
            "the gateway interrupted the admin write"
        );
        let sent: serde_json::Value = sent.unwrap().error_for_status().unwrap().json().unwrap();
        assert_eq!(sent["status"], "sent");
        assert_eq!(sent["report_id"], "busy-check-1");
        assert_eq!(during["state"], "busy", "{during}");
        assert_eq!(during["pending_admin_writes"], 1, "{during}");
        assert_eq!(activity()["state"], "idle");
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(stderr(&output).contains("meshy-dcc gateway restart"));
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["gateway_restart_pending"]["reason"], "gateway_busy");
        assert!(fixture.staged(SERVER_STAGE));
    })
    .await;
    intake_task.abort();
    result.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_updates_and_failed_commands_keep_their_json_contracts() {
    use axum::{Json, Router, routing::get};
    use meshy_dcc_transport::discovery::{
        file_registry::FileRegistry,
        types::{GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry},
    };
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let mut fixture = Fixture::new(true);
    fixture.stage(SERVER_STAGE);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    fixture.port = listener.local_addr().unwrap().port();
    let mut process = tokio::process::Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = process.id().unwrap();
    let registry = FileRegistry::new(fixture.registry()).unwrap();
    let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", fixture.port);
    sentinel.pid = Some(pid);
    registry.register(sentinel).unwrap();
    let server = fixture.cli.with_file_name("meshy-dcc-server");
    std::fs::write(
        &server,
        "#!/bin/sh\nprintf '%s' '{\"status\":\"staged\",\"latest_version\":\"9.0.0\"}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        fixture
            .registry()
            .join(format!("gateway-autolaunch-{}.json", fixture.port)),
        json!({"pid":pid, "leaves_staged_update":true, "executable":server}).to_string(),
    )
    .unwrap();
    let idle = Arc::new(AtomicBool::new(false));
    let activity_idle = idle.clone();
    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"service":"meshy-dcc-gateway"})) }),
        )
        .route(
            "/v1/instances",
            get(|| async { Json(json!({"total":0,"instances":[]})) }),
        )
        .route(
            "/v1/activity",
            get(move || async move {
                let state = if activity_idle.load(Ordering::Relaxed) {
                    "idle"
                } else {
                    "busy"
                };
                Json(json!({"state":state,"pending_admin_writes":0}))
            }),
        )
        .route(
            "/v1/update/check",
            get(|| async {
                Json(json!({"update_available":false,"latest_version":env!("CARGO_PKG_VERSION")}))
            }),
        );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let checked = tokio::task::spawn_blocking(move || {
        let check = fixture.run_with(&["--output", "json", "update", "check"], &[], &AUTO_START);
        // The staged update would normally restart this gateway once it is idle.
        idle.store(true, Ordering::Relaxed);
        let apply = fixture.run_with(
            &[
                "--output",
                "json",
                "update",
                "apply",
                "--yes",
                "--no-restart",
            ],
            &[],
            &AUTO_START,
        );
        idle.store(false, Ordering::Relaxed);
        let failed = fixture.run_with(
            &["--output", "json", "smoke", "--timeout-secs", "2"],
            &[],
            &AUTO_START,
        );
        (fixture, check, apply, failed)
    })
    .await
    .unwrap();
    task.abort();
    let (_fixture, check, apply, failed) = checked;
    assert!(
        process.try_wait().unwrap().is_none(),
        "the gateway was stopped"
    );
    for output in [&check, &failed] {
        assert!(
            stderr(output).contains("gateway restart"),
            "{}",
            stderr(output)
        );
    }
    assert!(check.status.success(), "{}", stderr(&check));
    assert!(apply.status.success(), "{}", stderr(&apply));
    assert!(!failed.status.success());
    let check: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
    let apply: serde_json::Value = serde_json::from_slice(&apply.stdout).unwrap();
    let failed: serde_json::Value = serde_json::from_slice(&failed.stdout)
        .unwrap_or_else(|error| panic!("{error}; stderr: {}", stderr(&failed)));
    assert_eq!(
        apply["server_update"],
        json!({"status":"staged", "latest_version":"9.0.0"})
    );
    assert_eq!(apply["gateway_restart"]["reason"], "no_restart");
    assert_eq!(failed["ok"], false, "{failed}");
    assert!(check.get("server_update").is_none(), "{check}");
    assert!(failed.get("server_update").is_none(), "{failed}");
    for report in [&check, &apply, &failed] {
        assert!(report.get("gateway_restart_pending").is_none(), "{report}");
    }
}

#[test]
fn a_gateway_with_no_staged_server_update_is_left_running() {
    let fixture = Fixture::new(true);
    let _stop = GatewayStop(&fixture);
    let output = fixture.run_with(&["--output", "json", "list"], &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    let first = fixture.gateway_pid().unwrap();
    let output = fixture.run_with(
        &["--output", "json", "search", "--query", "sphere"],
        &[],
        &AUTO_START,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fixture.gateway_pid(), Some(first));
    assert!(!stderr(&output).contains("restarting the idle gateway"));
}

/// A gateway a command that acts started is left alone, as before.
#[test]
fn a_gateway_started_by_a_command_that_acts_is_left_alone() {
    let fixture = Fixture::new(true);
    let _stop = GatewayStop(&fixture);
    let output = fixture.run_with(&["--output", "json", "gateway", "start"], &[], &AUTO_START);
    assert!(output.status.success(), "{}", stderr(&output));
    let first = fixture.gateway_pid().unwrap();
    fixture.stage(SERVER_STAGE);

    let output = fixture.run_with(
        &["--output", "json", "search", "--query", "sphere"],
        &[],
        &AUTO_START,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fixture.gateway_pid(), Some(first));
    assert!(!stderr(&output).contains("meshy-dcc-server update"));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report.get("gateway_restart_pending").is_none(), "{report}");
}
