//! The default instance registry lives under the user's home, so processes with
//! different temp directories share it. The temp-dir registry that earlier
//! releases used stays readable, and is never written, during the transition.

mod support;

use std::collections::BTreeSet;
use std::ffi::OsStr;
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
        let path = self.home().join(name);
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

/// Snapshot file paths and contents. Windows can deny reads of held lock files,
/// so record only their paths.
fn tree(dir: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for item in std::fs::read_dir(&next).unwrap() {
            let path = item.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let contents = if path.extension() == Some(OsStr::new("lock")) {
                    None
                } else {
                    Some(std::fs::read(&path).unwrap())
                };
                files.push((path, contents));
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

/// The legacy registry is read only while it belongs to this user and nobody
/// else can write it; a symlink counts by what it resolves to.
#[cfg(unix)]
#[test]
fn a_legacy_registry_others_can_write_is_ignored() {
    use std::os::unix::fs::PermissionsExt;
    let chmod = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let fixture = spawn_local_mcp_fixture();
    let port = local_mcp_port(&fixture);
    let sandbox = Sandbox::new();
    let temp = sandbox.temp("tmp");
    let legacy_dir = temp.join(LEGACY_DIR_NAME);
    let legacy = FileRegistry::new(&legacy_dir).unwrap();
    let mut older = ServiceEntry::new("blender", "127.0.0.1", port);
    older.display_name = Some("Legacy-Registry".to_string());
    legacy.register(older).unwrap();
    chmod(&legacy_dir, 0o755);
    let listed = || {
        let mut command = sandbox.cli(&temp);
        command.args(["--output", "json", "--gateway", "local", "list"]);
        display_names(&run_json(command)).contains("Legacy-Registry")
    };
    assert!(listed());

    for open in [0o777, 0o1777, 0o775] {
        chmod(&legacy_dir, open);
        assert!(!listed(), "{open:o}");
    }
    chmod(&legacy_dir, 0o755);
    chmod(&legacy_dir.join("services.json"), 0o666);
    assert!(!listed(), "services.json 666");
    chmod(&legacy_dir.join("services.json"), 0o644);
    assert!(listed());

    // A symlink to a directory others can write.
    let open = temp.join("open");
    std::fs::rename(&legacy_dir, &open).unwrap();
    chmod(&open, 0o777);
    std::os::unix::fs::symlink(&open, &legacy_dir).unwrap();
    assert!(!listed(), "symlink");
    chmod(&open, 0o755);
    assert!(listed());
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

/// A command that names its registry runs even when the default registry
/// cannot be placed: here the data root is relative and no registry override
/// is set.
#[test]
fn a_named_registry_runs_without_a_default_registry() {
    let sandbox = Sandbox::new();
    let temp = sandbox.temp("tmp");
    let named = sandbox.temp("named-registry");
    for args in [
        &["doctor", "--registry-dir"][..],
        &["gateway", "status", "--port", "1", "--registry-dir"][..],
        &[
            "gateway",
            "daemon",
            "status",
            "--port",
            "1",
            "--registry-dir",
        ][..],
    ] {
        let mut command = sandbox.cli(&temp);
        command
            .env("MESHY_DCC_DATA_DIR", "relative-data")
            .args(["--output", "json"])
            .args(args)
            .arg(&named);
        let value = run_json(command);
        let shown = match value.get("local") {
            Some(local) => &local["registry_dir"],
            None => &value["registry_dir"],
        };
        assert_eq!(
            shown,
            &Value::from(named.display().to_string()),
            "{args:?}: {value:#}"
        );
    }

    // Without one, the relative data root is still refused.
    let mut command = sandbox.cli(&temp);
    command
        .env("MESHY_DCC_DATA_DIR", "relative-data")
        .args(["--output", "json", "doctor"]);
    let output = command.output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("MESHY_DCC_REGISTRY_DIR"), "{stderr}");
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

/// Ends the host a test launched, even when the test fails.
#[cfg(unix)]
struct KillOnDrop(Option<i32>);

#[cfg(unix)]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: plain signal to a process this test started.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

/// While another instance of the DCC runs, `start-instance` for a new project
/// reads the start records of the legacy registry. An unreadable one there is
/// skipped: the host is launched, registers and the start succeeds.
#[cfg(unix)]
fn start_beside_unreadable_legacy_records(damage: impl FnOnce(&Path, &Path)) {
    let fixture = spawn_local_mcp_fixture();
    let port = local_mcp_port(&fixture);
    let sandbox = Sandbox::new();
    let temp = sandbox.temp("tmp");
    let running_project = sandbox.temp("project-a").canonicalize().unwrap();
    let project = sandbox.temp("project-b").canonicalize().unwrap();

    let user = FileRegistry::new(sandbox.user_registry()).unwrap();
    let mut running = ServiceEntry::new("custom-host", "127.0.0.1", port);
    running
        .metadata
        .insert("project".to_string(), running_project.display().to_string());
    user.register(running).unwrap();

    let legacy_dir = temp.join(LEGACY_DIR_NAME);
    let legacy_records = legacy_dir.join("start-instance");
    std::fs::create_dir_all(&legacy_records).unwrap();
    damage(&legacy_records, &running_project);
    let legacy_before = tree(&legacy_dir);

    let marker = sandbox.root.path().join("host-pid.txt");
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
                "printf '%s' \"$$\" > \"$1\"; exec sleep 60",
                "host",
                marker.display().to_string(),
            ],
        })
        .to_string(),
    )
    .unwrap();

    let mut command = sandbox.cli(&temp);
    command
        .args([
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
            "30",
            "--yes",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let host_pid = loop {
        if let Some(pid) = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|raw| raw.trim().parse::<u32>().ok())
        {
            break pid;
        }
        if child.try_wait().unwrap().is_some() || std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "host was not launched; stdout: {} stderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let _host = KillOnDrop(Some(host_pid as i32));

    // The host registers for its project.
    let mut launched = ServiceEntry::new("custom-host", "127.0.0.1", port).with_pid(host_pid);
    launched
        .metadata
        .insert("project".to_string(), project.display().to_string());
    launched
        .metadata
        .insert("dispatch_status".to_string(), "ready".to_string());
    user.register(launched.clone()).unwrap();

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], true, "{report:#}");
    assert_eq!(report["launched"], true, "{report:#}");
    assert_eq!(
        report["instance"]["instance_id"],
        launched.instance_id.to_string(),
        "{report:#}"
    );
    assert_eq!(
        tree(&legacy_dir),
        legacy_before,
        "legacy registry is read-only"
    );
}

#[cfg(unix)]
fn legacy_index_for(project: &Path) -> String {
    serde_json::json!({
        "operations": {
            format!("custom-host|{}", project.display().to_string().to_ascii_lowercase()): "old-op",
        },
    })
    .to_string()
}

#[cfg(unix)]
#[test]
fn start_instance_skips_an_unreadable_legacy_start_index() {
    start_beside_unreadable_legacy_records(|records, _| {
        std::fs::write(records.join("index.json"), "{not json").unwrap();
    });
}

#[cfg(unix)]
#[test]
fn start_instance_skips_an_unreadable_legacy_start_record() {
    start_beside_unreadable_legacy_records(|records, project| {
        std::fs::write(records.join("index.json"), legacy_index_for(project)).unwrap();
        std::fs::write(records.join("old-op.json"), "{not json").unwrap();
    });
}

#[cfg(unix)]
#[test]
fn start_instance_skips_a_legacy_start_record_of_a_newer_schema() {
    start_beside_unreadable_legacy_records(|records, project| {
        let mut record = serde_json::to_value(
            meshy_dcc_lifecycle::domain::start_instance::LifecycleOperation::new(
                "old-op",
                "custom-host",
                project,
                Path::new("/bin/sh"),
                None,
            ),
        )
        .unwrap();
        record["schema_version"] = 99.into();
        std::fs::write(records.join("index.json"), legacy_index_for(project)).unwrap();
        std::fs::write(records.join("old-op.json"), record.to_string()).unwrap();
    });
}
