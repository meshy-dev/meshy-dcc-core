//! The default instance registry lives under the user's home, so processes with
//! different temp directories share it. The temp-dir registry that earlier
//! releases used stays readable, and is never written, during the transition.

mod support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::ServiceEntry;
use serde_json::Value;
use tempfile::TempDir;

use support::*;

const LEGACY_DIR_NAME: &str = "meshy-dcc-registry";

/// A throwaway home plus any number of per-process temp directories.
struct Sandbox {
    root: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let sandbox = Self {
            root: TempDir::new().unwrap(),
        };
        std::fs::create_dir_all(sandbox.home()).unwrap();
        sandbox
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn user_registry(&self) -> PathBuf {
        self.home().join(".meshy-dcc").join("registry")
    }

    fn temp(&self, name: &str) -> PathBuf {
        let path = self.root.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// CLI with no registry or data-dir override, this home, and `temp` as its
    /// temp directory.
    fn cli(&self, temp: &Path) -> Command {
        let mut command = cli_command();
        command
            .current_dir(self.root.path())
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env("CFFIXED_USER_HOME", self.home())
            .env("TMPDIR", temp)
            .env("TMP", temp)
            .env("TEMP", temp)
            .env("MESHY_DCC_CLI_NO_AUTO_GATEWAY", "true")
            .env("MESHY_DCC_TELEMETRY", "0")
            .env(
                "MESHY_DCC_GATEWAY_PROFILES_FILE",
                self.root.path().join("gateway-profiles.json"),
            )
            .env_remove("MESHY_DCC_REGISTRY_DIR")
            .env_remove("MESHY_DCC_DATA_DIR")
            .env_remove("MESHY_DCC_GATEWAY_PROFILE")
            .env_remove("MESHY_DCC_BASE_URL");
        command
    }
}

fn run_json(mut command: Command) -> Value {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn display_names(list: &Value) -> BTreeSet<String> {
    list["instances"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|instance| instance["display_name"].as_str().map(str::to_string))
        .collect()
}

/// Every file under `dir` with its contents, to prove a read left it untouched.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for item in std::fs::read_dir(&next).unwrap() {
            let path = item.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push((path.clone(), std::fs::read(&path).unwrap()));
            }
        }
    }
    files.sort();
    files
}

#[test]
fn list_merges_the_user_registry_with_the_legacy_temp_registry() {
    let fixture = spawn_local_mcp_fixture();
    let port = local_mcp_port(&fixture);
    let sandbox = Sandbox::new();
    let agent_temp = sandbox.temp("agent-tmp");
    let desktop_temp = sandbox.temp("desktop-tmp");

    // Started through the current CLI: registered in the user registry.
    let user = FileRegistry::new(sandbox.user_registry()).unwrap();
    let mut current = ServiceEntry::new("photoshop", "127.0.0.1", port);
    current.display_name = Some("User-Registry".to_string());
    user.register(current.clone()).unwrap();

    // Started from the desktop by an older connector: still in its temp dir,
    // together with a stale copy of the row above.
    let legacy_dir = desktop_temp.join(LEGACY_DIR_NAME);
    let legacy = FileRegistry::new(&legacy_dir).unwrap();
    let mut older = ServiceEntry::new("blender", "127.0.0.1", port);
    older.display_name = Some("Legacy-Registry".to_string());
    legacy.register(older).unwrap();
    let mut stale = current.clone();
    stale.display_name = Some("Stale-Copy".to_string());
    legacy.register(stale).unwrap();
    let legacy_before = tree(&legacy_dir);

    let mut command = sandbox.cli(&desktop_temp);
    command.args(["--output", "json", "--gateway", "local", "list"]);
    let list = run_json(command);

    let user_registry = sandbox.user_registry().display().to_string();
    assert_eq!(list["registry_dir"], user_registry);
    assert_eq!(list["total"], 2, "{list:#}");
    assert_eq!(
        display_names(&list),
        BTreeSet::from(["User-Registry".to_string(), "Legacy-Registry".to_string()])
    );
    assert_eq!(
        tree(&legacy_dir),
        legacy_before,
        "legacy registry is read-only"
    );

    // A process with another temp directory resolves the same registry.
    let mut command = sandbox.cli(&agent_temp);
    command.args(["--output", "json", "--gateway", "local", "list"]);
    let list = run_json(command);
    assert_eq!(list["registry_dir"], user_registry);
    assert_eq!(
        display_names(&list),
        BTreeSet::from(["User-Registry".to_string()])
    );
}

#[test]
fn explicit_registry_dir_wins_and_skips_the_legacy_registry() {
    let fixture = spawn_local_mcp_fixture();
    let port = local_mcp_port(&fixture);
    let sandbox = Sandbox::new();
    let temp = sandbox.temp("tmp");
    let pinned = sandbox.temp("pinned");
    let data = sandbox.temp("data");

    let legacy = FileRegistry::new(temp.join(LEGACY_DIR_NAME)).unwrap();
    let mut older = ServiceEntry::new("blender", "127.0.0.1", port);
    older.display_name = Some("Legacy-Registry".to_string());
    legacy.register(older).unwrap();

    let mut command = sandbox.cli(&temp);
    command
        .env("MESHY_DCC_REGISTRY_DIR", &pinned)
        .env("MESHY_DCC_DATA_DIR", &data)
        .args(["--output", "json", "--gateway", "local", "list"]);
    let list = run_json(command);
    assert_eq!(list["registry_dir"], pinned.display().to_string());
    assert_eq!(list["total"], 0, "{list:#}");

    // Without the override, the data root decides.
    let mut command = sandbox.cli(&temp);
    command.env("MESHY_DCC_DATA_DIR", &data).args([
        "--output",
        "json",
        "--gateway",
        "local",
        "list",
    ]);
    let list = run_json(command);
    assert_eq!(
        list["registry_dir"],
        data.join("registry").display().to_string()
    );
}

#[test]
fn relative_home_is_refused() {
    let sandbox = Sandbox::new();
    let temp = sandbox.temp("tmp");
    let mut command = sandbox.cli(&temp);
    command
        .env("HOME", "relative-home")
        .env("USERPROFILE", "relative-home")
        .args(["--output", "json", "--gateway", "local", "list"]);
    let output = command.output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("MESHY_DCC_REGISTRY_DIR"), "{stderr}");
    assert!(!temp.join(LEGACY_DIR_NAME).exists());
}

#[cfg(unix)]
#[test]
fn start_instance_points_the_host_at_the_user_registry() {
    let sandbox = Sandbox::new();
    let temp = sandbox.temp("tmp");
    let project = sandbox.temp("project");
    let report = project.join("registry-env.txt");
    let plan = sandbox.root.path().join("plan.json");
    std::fs::write(
        &plan,
        serde_json::json!({
            "schema_version": 1,
            "dcc_type": "custom-host",
            "executable": "/bin/sh",
            "argv": [
                "{executable}",
                "-c",
                "printf '%s' \"$MESHY_DCC_REGISTRY_DIR\" > \"$1\"",
                "host",
                report.display().to_string(),
            ],
        })
        .to_string(),
    )
    .unwrap();

    let mut command = sandbox.cli(&temp);
    command.args([
        "--output",
        "json",
        "start-instance",
        "--dcc-type",
        "custom-host",
        "--project",
        project.to_str().unwrap(),
        "--launch-plan",
        plan.to_str().unwrap(),
        "--timeout-secs",
        "1",
        "--yes",
    ]);
    // The host never registers, so the command reports a timeout; only the
    // environment the host was given matters here.
    let output = command.output().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !report.is_file() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let observed = std::fs::read_to_string(&report).unwrap_or_else(|error| {
        panic!(
            "host did not run ({error}); stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(observed, sandbox.user_registry().display().to_string());
    assert!(!temp.join(LEGACY_DIR_NAME).exists());
}
