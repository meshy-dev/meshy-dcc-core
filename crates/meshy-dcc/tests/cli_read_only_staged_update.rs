//! Status reads and diagnosis leave a staged update for the next command that acts.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;

struct Fixture {
    root: tempfile::TempDir,
    cli: PathBuf,
    staging: PathBuf,
    catalog: PathBuf,
    port: u16,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        // A copy, so nothing could ever replace the binary other tests run.
        let source = Path::new(env!("CARGO_BIN_EXE_meshy-dcc"));
        let cli = root.path().join(source.file_name().unwrap());
        std::fs::copy(source, &cli).unwrap();
        #[cfg(target_os = "windows")]
        let update_root = root.path().join("appdata");
        #[cfg(target_os = "linux")]
        let update_root = root.path().join("xdg-data");
        #[cfg(target_os = "macos")]
        let update_root = root.path().join("home/Library/Application Support");
        let staging = update_root.join("update/meshy-dcc");
        std::fs::create_dir_all(&staging).unwrap();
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
            staging,
            catalog,
            port,
        };
        fixture.stage();
        fixture
    }

    /// A legacy unsigned stage: any command that applies staged updates
    /// quarantines it, and none ever executes these bytes.
    fn stage(&self) {
        std::fs::write(self.staging.join("pending.marker"), "pending").unwrap();
        std::fs::write(
            self.staging.join("pending.bin"),
            "unsigned fixture; never executed",
        )
        .unwrap();
    }

    fn staged(&self) -> bool {
        let marker = std::fs::read_to_string(self.staging.join("pending.marker"));
        let binary = std::fs::read_to_string(self.staging.join("pending.bin"));
        match (marker, binary) {
            (Ok(marker), Ok(binary)) => {
                assert_eq!(marker, "pending");
                assert_eq!(binary, "unsigned fixture; never executed");
                true
            }
            (Err(_), Err(_)) => false,
            other => panic!("staging half quarantined: {other:?}"),
        }
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        let root = self.root.path();
        let base_url = format!("http://127.0.0.1:{}", self.port);
        Command::new(&self.cli)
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
            .output()
            .unwrap()
    }
}

#[test]
fn read_only_commands_leave_a_staged_update_for_the_next_command() {
    let fixture = Fixture::new();
    let catalog = fixture.catalog.to_str().unwrap();
    let port = fixture.port.to_string();
    for args in [
        vec!["--output", "json", "doctor", "--gateway-port", &port],
        vec!["--output", "json", "--gateway", "local", "list"],
        vec!["--output", "json", "dcc-types", "--catalog", catalog],
        vec!["--output", "json", "health"],
        vec!["--output", "json", "gateway", "status"],
    ] {
        // `health` fails here (no gateway runs); the staged update must stay either way.
        let output = fixture.run(&args);
        assert!(
            fixture.staged(),
            "{args:?} applied the staged update; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Commands that act still apply it, before they fail for want of a gateway.
    for args in [
        vec!["call", "blender.abcd1234.inspect", "--json", "{}"],
        vec!["install", "--dcc-type", "fixture", "--catalog", catalog],
    ] {
        let output = fixture.run(&args);
        assert!(
            !fixture.staged(),
            "{args:?} left the staged update; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        fixture.stage();
    }
}
