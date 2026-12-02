//! End-to-end coverage for `meshy-dcc doctor` adapter import probes.
//!
//! Kept separate from `cli_e2e.rs` so that file stays under the repository's
//! Rust test-file line limit.

mod support;

use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::ServiceEntry;
use tempfile::{NamedTempFile, TempDir};

use support::*;

/// A registered adapter with no configured interpreter must not be reported as
/// broken: an unrun probe is not evidence of a failing adapter.
#[test]
fn doctor_adapter_imports_skip_without_an_interpreter() {
    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cli_bin = env!("CARGO_BIN_EXE_meshy-dcc");
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    file_registry
        .register(ServiceEntry::new("maya", "127.0.0.1", 18080))
        .unwrap();

    let envs = [
        ("MESHY_DCC_REGISTRY_DIR", registry_s.as_str()),
        ("MESHY_DCC_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
        ("MESHY_DCC_PYTHON_EXECUTABLE", ""),
    ];

    let doctor = run_json_with_env(
        &[
            "--auto-gateway-bin",
            cli_bin,
            "doctor",
            "--gateway-port",
            &port_s,
            "--adapter-catalog",
            FIXTURE_CATALOG,
        ],
        &envs,
    );

    assert_eq!(doctor["local"]["inventory"]["total"], 1);
    // The registered DCC type is observed, so the probe is attempted.
    assert_eq!(doctor["adapter_imports"]["total"], 1);
    let probe = &doctor["adapter_imports"]["probes"][0];
    assert_eq!(probe["dcc_type"], "maya");
    assert_eq!(probe["distribution"], "meshy-dcc-maya");
    assert_eq!(probe["module"], "meshy_dcc_maya");
    // No interpreter configured means "not checked", never "broken".
    assert_eq!(probe["status"], "unavailable");
    assert_eq!(probe["reason"], "no_interpreter");
    assert_eq!(doctor["adapter_imports"]["failures"], 0);
    assert_eq!(doctor["status"], "ok");
}

/// The headline capability of PIP-3530, on a real interpreter: distribution
/// metadata present but the module gone (an editable install whose source
/// checkout was deleted) must be graded `unimportable`, not silently `ok`.
#[test]
fn doctor_flags_unimportable_adapter_on_a_real_interpreter() {
    let Some(python) = real_python() else {
        eprintln!("skipping: no python interpreter available");
        return;
    };

    // A fake site-packages holding only `*.dist-info`: the module is absent,
    // which is exactly the broken-editable-install shape. The synthetic dcc
    // type keeps the probe independent of what the runner has installed.
    let site = TempDir::new().unwrap();
    let dist_info = site.path().join("meshy_dcc_mayaprobe-9.9.9.dist-info");
    std::fs::create_dir_all(&dist_info).unwrap();
    std::fs::write(
        dist_info.join("METADATA"),
        "Metadata-Version: 2.1\nName: meshy-dcc-mayaprobe\nVersion: 9.9.9\n",
    )
    .unwrap();

    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    file_registry
        .register(ServiceEntry::new("mayaprobe", "127.0.0.1", 18080))
        .unwrap();

    let output = cli_command()
        .args([
            "--output",
            "json",
            "doctor",
            "--registry-dir",
            &registry_s,
            "--gateway-port",
            &port_s,
            "--adapter-python",
            &format!("mayaprobe={python}"),
        ])
        .env("MESHY_DCC_REGISTRY_DIR", &registry_s)
        .env("MESHY_DCC_GATEWAY_PROFILES_FILE", &profiles_s)
        .env("PYTHONPATH", site.path())
        .env_remove("MESHY_DCC_PYTHON_EXECUTABLE")
        .output()
        .unwrap();

    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("doctor did not emit JSON: {err}"));
    let probe = &value["adapter_imports"]["probes"][0];

    assert_eq!(probe["distribution"], "meshy-dcc-mayaprobe");
    assert_eq!(probe["module"], "meshy_dcc_mayaprobe");
    // Distribution metadata is visible, but the import fails.
    assert_eq!(probe["dist_version"], "9.9.9");
    assert_eq!(probe["imported"], false);
    assert_eq!(probe["error_type"], "ModuleNotFoundError");
    assert_eq!(probe["status"], "unimportable");

    // The whole point of PIP-3530: a broken install must not look healthy.
    assert_eq!(value["adapter_imports"]["failures"], 1);
    assert_eq!(value["status"], "degraded");
    assert!(
        !output.status.success(),
        "doctor must exit non-zero for a broken adapter install"
    );
}

/// An unlaunchable interpreter is also "not checked", not a broken adapter.
#[test]
fn doctor_adapter_imports_report_unlaunchable_interpreters() {
    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cli_bin = env!("CARGO_BIN_EXE_meshy-dcc");
    let missing = registry.path().join("no-such-python");
    let missing_s = missing.to_string_lossy().to_string();

    let envs = [
        ("MESHY_DCC_REGISTRY_DIR", registry_s.as_str()),
        ("MESHY_DCC_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
    ];

    let doctor = run_json_with_env(
        &[
            "--auto-gateway-bin",
            cli_bin,
            "doctor",
            "--gateway-port",
            &port_s,
            "--adapter-python",
            &format!("maya={missing_s}"),
        ],
        &envs,
    );

    assert_eq!(doctor["adapter_imports"]["total"], 1);
    let probe = &doctor["adapter_imports"]["probes"][0];
    assert_eq!(probe["dcc_type"], "maya");
    assert_eq!(probe["python_source"], "cli_override");
    assert_eq!(probe["status"], "unavailable");
    assert!(
        probe["reason"]
            .as_str()
            .unwrap()
            .starts_with("interpreter_not_launchable"),
        "reason was {}",
        probe["reason"]
    );
    assert_eq!(doctor["adapter_imports"]["failures"], 0);
    assert_eq!(doctor["status"], "ok");
}

/// Healthy, version-skewed and absent adapters are graded on a real
/// interpreter, the `adapter_imports` summary keeps its fields, and the
/// probes' private output spools are gone once doctor exits.
#[test]
fn doctor_grades_healthy_skewed_and_absent_adapters_on_a_real_interpreter() {
    let Some(python) = real_python() else {
        eprintln!("skipping: no python interpreter available");
        return;
    };

    let site = TempDir::new().unwrap();
    for (dcc, module_version, dist_version) in [
        ("okprobe", "1.2.3", "1.2.3"),
        ("skewprobe", "2.0.0", "2.0.1"),
    ] {
        let package = site.path().join(format!("meshy_dcc_{dcc}"));
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("__init__.py"),
            format!("__version__ = '{module_version}'\n"),
        )
        .unwrap();
        let dist_info = site
            .path()
            .join(format!("meshy_dcc_{dcc}-{dist_version}.dist-info"));
        std::fs::create_dir_all(&dist_info).unwrap();
        std::fs::write(
            dist_info.join("METADATA"),
            format!("Metadata-Version: 2.1\nName: meshy-dcc-{dcc}\nVersion: {dist_version}\n"),
        )
        .unwrap();
    }
    // Probe spools live under the system temp directory; point it at an empty
    // directory this test owns so anything left behind is visible.
    let temp_root = TempDir::new().unwrap();

    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();

    let output = cli_command()
        .args([
            "--output",
            "json",
            "doctor",
            "--registry-dir",
            &registry_s,
            "--gateway-port",
            &port_s,
            "--adapter-python",
            &format!("okprobe={python}"),
            "--adapter-python",
            &format!("skewprobe={python}"),
            "--adapter-python",
            &format!("goneprobe={python}"),
        ])
        .env("MESHY_DCC_REGISTRY_DIR", &registry_s)
        .env("MESHY_DCC_GATEWAY_PROFILES_FILE", &profiles_s)
        .env("PYTHONPATH", site.path())
        .env("TMPDIR", temp_root.path())
        .env("TMP", temp_root.path())
        .env("TEMP", temp_root.path())
        .env_remove("MESHY_DCC_PYTHON_EXECUTABLE")
        .output()
        .unwrap();

    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("doctor did not emit JSON: {err}"));
    let summary = &value["adapter_imports"];
    let mut fields: Vec<&str> = summary
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "failures",
            "probes",
            "python_executable_env",
            "total",
            "unavailable"
        ]
    );
    let status_of = |dcc: &str| {
        summary["probes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|probe| probe["dcc_type"] == dcc)
            .unwrap_or_else(|| panic!("no probe for {dcc}: {summary}"))["status"]
            .clone()
    };
    assert_eq!(status_of("okprobe"), "ok", "{summary}");
    assert_eq!(status_of("skewprobe"), "version_mismatch", "{summary}");
    assert_eq!(status_of("goneprobe"), "missing", "{summary}");
    assert_eq!(summary["total"], 3);
    assert_eq!(summary["failures"], 2);
    assert_eq!(summary["unavailable"], 0);
    assert_eq!(value["status"], "degraded");
    assert!(!output.status.success());

    let leftovers: Vec<_> = std::fs::read_dir(temp_root.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert!(
        leftovers.is_empty(),
        "doctor left files in the temp directory: {leftovers:?}"
    );
}

/// `ps` start time of `pid`, or an empty string once it is gone. It tells a
/// recorded process apart from a later one that reused its PID.
#[cfg(unix)]
fn process_start(pid: &str) -> String {
    let output = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", pid])
        .output()
        .expect("ps must run");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Start doctor on a probe whose import records the interpreter and a helper
/// and then hangs, send doctor `signal` (a `kill` signal name), and return how
/// doctor exited once the probe's processes and its output spool are gone.
/// The probe runs outside the terminal's process group, so a signal the
/// terminal sends (Ctrl-C, a closed window) would never reach it on its own.
#[cfg(unix)]
fn signal_doctor_during_probe(signal: &str) -> Option<std::process::ExitStatus> {
    use std::time::{Duration, Instant};

    let Some(python) = real_python() else {
        eprintln!("skipping: no python interpreter available");
        return None;
    };

    let site = TempDir::new().unwrap();
    let package = site.path().join("meshy_dcc_sigprobe");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("__init__.py"),
        r#"import os, subprocess, sys, time
helper = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"], stdin=subprocess.DEVNULL)
records = os.environ["MESHY_DCC_TEST_PROBE_RECORDS"]
with open(records + ".tmp", "w") as handle:
    for pid in (os.getpid(), helper.pid):
        start = subprocess.check_output(["ps", "-o", "lstart=", "-p", str(pid)], universal_newlines=True)
        handle.write("%d %s\n" % (pid, start.strip()))
os.rename(records + ".tmp", records)
time.sleep(60)
"#,
    )
    .unwrap();
    let records = site.path().join("records");
    // The probe's spool goes under the temporary directory; an empty one
    // this test owns shows whether it is removed.
    let temp_root = TempDir::new().unwrap();

    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();

    let mut doctor = cli_command()
        .args([
            "--output",
            "json",
            "doctor",
            "--registry-dir",
            &registry_s,
            "--gateway-port",
            &port_s,
            "--adapter-python",
            &format!("sigprobe={python}"),
        ])
        .env("MESHY_DCC_REGISTRY_DIR", &registry_s)
        .env("MESHY_DCC_GATEWAY_PROFILES_FILE", &profiles_s)
        .env("PYTHONPATH", site.path())
        .env("MESHY_DCC_TEST_PROBE_RECORDS", &records)
        .env("TMPDIR", temp_root.path())
        .env_remove("MESHY_DCC_PYTHON_EXECUTABLE")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    while !records.exists() {
        if Instant::now() >= deadline || doctor.try_wait().unwrap().is_some() {
            let _ = doctor.kill();
            panic!("the probe never started its helper");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let probe: Vec<(String, String)> = std::fs::read_to_string(&records)
        .unwrap()
        .lines()
        .map(|line| {
            let (pid, start) = line.split_once(' ').unwrap();
            (pid.to_string(), start.to_string())
        })
        .collect();
    assert_eq!(probe.len(), 2, "interpreter and helper are recorded");

    let sent = std::process::Command::new("kill")
        .args([&format!("-{signal}"), &doctor.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = doctor.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = doctor.kill();
            panic!("doctor did not exit after SIG{signal}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let deadline = Instant::now() + Duration::from_secs(2);
    for (pid, start) in &probe {
        while process_start(pid) == *start {
            if Instant::now() >= deadline {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", pid])
                    .status();
                panic!("probe process {pid} outlived doctor after SIG{signal}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let leftovers: Vec<_> = std::fs::read_dir(temp_root.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert!(
        leftovers.is_empty(),
        "the probe's spool outlived doctor after SIG{signal}: {leftovers:?}"
    );
    Some(status)
}

/// Ctrl-C stops the running probe, and doctor exits as cancelled.
#[cfg(unix)]
#[test]
fn interrupting_doctor_stops_the_running_adapter_probe() {
    let Some(status) = signal_doctor_during_probe("INT") else {
        return;
    };
    assert_eq!(status.code(), Some(5), "SIGINT exits with Cancelled");
}

/// Closing the terminal stops the running probe, and doctor still ends by
/// the hangup.
#[cfg(unix)]
#[test]
fn hanging_up_on_doctor_stops_the_running_adapter_probe() {
    use std::os::unix::process::ExitStatusExt;

    let Some(status) = signal_doctor_during_probe("HUP") else {
        return;
    };
    assert_eq!(status.signal(), Some(libc::SIGHUP), "{status:?}");
}

/// SIGTERM stops the running probe, and doctor still ends by the signal.
#[cfg(unix)]
#[test]
fn terminating_doctor_stops_the_running_adapter_probe() {
    use std::os::unix::process::ExitStatusExt;

    let Some(status) = signal_doctor_during_probe("TERM") else {
        return;
    };
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
}

/// Every file under `dir` (relative path -> bytes), to prove doctor changed nothing.
/// A sentinel `.lock` is compared by length only: its owner holds an exclusive
/// lock, which on Windows refuses every read, even from this process.
fn dir_snapshot(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(
        root: &std::path::Path,
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<String, Vec<u8>>,
    ) {
        for entry in std::fs::read_dir(dir).unwrap().filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let bytes = if path.extension().is_some_and(|ext| ext == "lock") {
                    std::fs::metadata(&path)
                        .unwrap()
                        .len()
                        .to_le_bytes()
                        .to_vec()
                } else {
                    std::fs::read(&path).unwrap()
                };
                out.insert(rel, bytes);
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// `doctor` is the read-only view of the control plane: it reports a dead row
/// but must not evict it, and must leave every registry file byte-identical.
#[test]
fn doctor_reports_dead_rows_without_touching_the_registry() {
    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cli_bin = env!("CARGO_BIN_EXE_meshy-dcc");

    // A live row (this test process owns its sentinel lock) plus a ghost whose
    // owner PID does not exist, written into services.json by hand.
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    file_registry
        .register(ServiceEntry::new("maya", "127.0.0.1", 18080))
        .unwrap();
    let ghost = ServiceEntry::new("blender", "127.0.0.1", 18081).with_pid(u32::MAX);
    let ghost_id = ghost.instance_id.to_string();
    let services = registry.path().join("services.json");
    let mut rows: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&services).unwrap()).unwrap();
    rows.push(serde_json::to_value(&ghost).unwrap());
    std::fs::write(&services, serde_json::to_vec_pretty(&rows).unwrap()).unwrap();
    let before = dir_snapshot(registry.path());

    let envs = [
        ("MESHY_DCC_REGISTRY_DIR", registry_s.as_str()),
        ("MESHY_DCC_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
        ("MESHY_DCC_PYTHON_EXECUTABLE", ""),
    ];
    let doctor = run_json_with_env(
        &[
            "--auto-gateway-bin",
            cli_bin,
            "doctor",
            "--gateway-port",
            &port_s,
        ],
        &envs,
    );

    let inventory = &doctor["local"]["inventory"];
    assert_eq!(inventory["ok"], true);
    assert_eq!(inventory["read_only"], true);
    assert_eq!(inventory["total"], 1, "only the live row is an instance");
    let dead = inventory["dead"].as_array().unwrap();
    assert_eq!(dead.len(), 1, "the ghost is reported, not evicted");
    assert_eq!(dead[0]["dcc_type"], "blender");
    assert_eq!(dead[0]["instance_id"], ghost_id.as_str());
    assert_eq!(
        dir_snapshot(registry.path()),
        before,
        "doctor must leave every registry file byte-identical"
    );
}

/// A corrupt registry is reported as an error and left for its owner to deal
/// with: doctor must not quarantine (rename) it.
#[test]
fn doctor_leaves_a_corrupt_registry_in_place() {
    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cli_bin = env!("CARGO_BIN_EXE_meshy-dcc");
    std::fs::write(registry.path().join("services.json"), b"{ not json").unwrap();
    let before = dir_snapshot(registry.path());

    let envs = [
        ("MESHY_DCC_REGISTRY_DIR", registry_s.as_str()),
        ("MESHY_DCC_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
        ("MESHY_DCC_PYTHON_EXECUTABLE", ""),
    ];
    let doctor = run_json_with_env(
        &[
            "--auto-gateway-bin",
            cli_bin,
            "doctor",
            "--gateway-port",
            &port_s,
        ],
        &envs,
    );

    assert_eq!(doctor["local"]["inventory"]["ok"], false);
    assert!(
        doctor["local"]["inventory"]["error"]
            .as_str()
            .unwrap()
            .contains("left untouched"),
        "{}",
        doctor["local"]["inventory"]
    );
    assert_eq!(dir_snapshot(registry.path()), before);
}
