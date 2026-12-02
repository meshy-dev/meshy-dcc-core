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
    update_root: PathBuf,
    catalog: PathBuf,
    port: u16,
}

impl Fixture {
    /// A copy of the CLI in its own directory, so nothing could ever replace
    /// the binary other tests run. With `server`, a second copy named
    /// `meshy-dcc-server` sits beside it, as in the installed layout; its
    /// `gateway` subcommand runs the same gateway.
    fn new(server: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_BIN_EXE_meshy-dcc"));
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cli = bin.join(source.file_name().unwrap());
        std::fs::copy(source, &cli).unwrap();
        if server {
            let name = format!("meshy-dcc-server{}", std::env::consts::EXE_SUFFIX);
            std::fs::copy(source, bin.join(name)).unwrap();
        }
        #[cfg(target_os = "windows")]
        let update_root = root.path().join("appdata/update");
        #[cfg(target_os = "linux")]
        let update_root = root.path().join("xdg-data/update");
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
            command.env_remove(name);
        }
        command.output().unwrap()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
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
