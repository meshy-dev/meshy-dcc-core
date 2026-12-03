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

/// Probe import that records the interpreter and a helper holding its
/// output, then hangs.
#[cfg(unix)]
const HANGING_PROBE: &str = r#"import os, subprocess, sys, time
helper = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"], stdin=subprocess.DEVNULL)
records = os.environ["MESHY_DCC_TEST_PROBE_RECORDS"]
with open(records + ".tmp", "w") as handle:
    for pid in (os.getpid(), helper.pid):
        start = subprocess.check_output(["ps", "-o", "lstart=", "-p", str(pid)], universal_newlines=True)
        handle.write("%d %s\n" % (pid, start.strip()))
os.rename(records + ".tmp", records)
time.sleep(60)
"#;

/// Probe import that records the interpreter and finishes two seconds later,
/// long enough for a signal to arrive while it runs.
#[cfg(unix)]
const FINISHING_PROBE: &str = r#"import os, subprocess, time
records = os.environ["MESHY_DCC_TEST_PROBE_RECORDS"]
start = subprocess.check_output(["ps", "-o", "lstart=", "-p", str(os.getpid())], universal_newlines=True)
with open(records + ".tmp", "w") as handle:
    handle.write("%d %s\n" % (os.getpid(), start.strip()))
os.rename(records + ".tmp", records)
time.sleep(2)
"#;

/// Probe import that starts a helper holding its output and exits at once.
/// The helper records itself once the interpreter is gone, writes a line to
/// stderr every 50 ms for 1.5 s of running time, then prints the report.
#[cfg(unix)]
const SUSPENDABLE_PROBE: &str = r#"import os, subprocess, sys
helper = """
import json, os, subprocess, sys, time
parent = int(sys.argv[1])
while os.getppid() == parent:
    time.sleep(0.01)
records = os.environ['MESHY_DCC_TEST_PROBE_RECORDS']
start = subprocess.check_output(['ps', '-o', 'lstart=', '-p', str(os.getpid())], universal_newlines=True)
with open(records + '.tmp', 'w') as handle:
    handle.write('%d %s' % (os.getpid(), start.strip()) + chr(10))
os.rename(records + '.tmp', records)
for _ in range(30):
    sys.stderr.write('x' * 100 + chr(10))
    sys.stderr.flush()
    time.sleep(0.05)
print(json.dumps({'imported': True, 'module_version': 'helper-final'}))
"""
subprocess.Popen([sys.executable, "-c", helper, str(os.getpid())], stdin=subprocess.DEVNULL)
sys.exit(0)
"#;

/// Import of a second adapter: records its PID, so a test can tell whether
/// doctor started it, and finishes two seconds later.
#[cfg(unix)]
const SECOND_PROBE: &str = r#"import os, time
with open(os.environ["MESHY_DCC_TEST_PROBE_RECORDS"] + "-zprobe", "w") as handle:
    handle.write("%d\n" % os.getpid())
time.sleep(2)
"#;

/// How `ProbingDoctor` starts doctor.
#[cfg(unix)]
#[derive(Default)]
struct DoctorSetup<'a> {
    /// Import of the `sigprobe` adapter, the first one probed.
    probe: &'a str,
    /// Import of a `zprobe` adapter, probed after `sigprobe`.
    second_probe: Option<&'a str>,
    /// Signals set to `SIG_DFL` or `SIG_IGN` before doctor starts.
    dispositions: &'a [(i32, libc::sighandler_t)],
    /// `MESHY_DCC_TEST_PAUSE` points, comma-separated.
    pause: &'a str,
    /// Start doctor in a new session, whose process group is orphaned, as a
    /// command run directly by `ssh -t` or `docker exec -it` is: there is no
    /// job control that could continue it.
    orphaned: bool,
}

/// Doctor probing adapters. A probe runs outside the terminal's process
/// group, so a signal the terminal sends (Ctrl-C, a closed window) would
/// never reach it on its own. Doctor leads its own process group, as a job
/// a shell starts does, unless it is started orphaned.
#[cfg(unix)]
struct ProbingDoctor {
    doctor: std::process::Child,
    /// PID and `ps` start time of each process the probe recorded.
    probe: Vec<(String, String)>,
    records: std::path::PathBuf,
    /// Where doctor logs the `MESHY_DCC_TEST_PAUSE` points it reaches.
    pauses: TempDir,
    /// The temporary directory doctor's probe spool goes under.
    temp_root: TempDir,
    _site: TempDir,
    _registry: TempDir,
    _profiles: NamedTempFile,
}

#[cfg(unix)]
impl ProbingDoctor {
    /// Start doctor on a probe running `probe_body`, with each listed signal
    /// set to its disposition (`SIG_DFL` or `SIG_IGN`) and core dumps off,
    /// and return once the probe has recorded its processes.
    fn start(probe_body: &str, dispositions: &[(i32, libc::sighandler_t)]) -> Option<Self> {
        Self::start_with(DoctorSetup {
            probe: probe_body,
            dispositions,
            ..DoctorSetup::default()
        })
    }

    /// Start doctor as `setup` says, and return once the first probe has
    /// recorded its processes.
    fn start_with(setup: DoctorSetup) -> Option<Self> {
        let mut doctor = Self::spawn(setup)?;
        doctor.wait_for_records();
        Some(doctor)
    }

    /// Start doctor as `setup` says, with core dumps off, without waiting.
    fn spawn(setup: DoctorSetup) -> Option<Self> {
        use std::os::unix::process::CommandExt;

        let Some(python) = real_python() else {
            eprintln!("skipping: no python interpreter available");
            return None;
        };
        let site = TempDir::new().unwrap();
        let records = site.path().join("records");
        let pauses = TempDir::new().unwrap();
        let temp_root = TempDir::new().unwrap();
        let port_s = unused_loopback_port().to_string();
        let registry = TempDir::new().unwrap();
        let registry_s = registry.path().to_string_lossy().to_string();
        let profiles = NamedTempFile::new().unwrap();
        let profiles_s = profiles.path().to_string_lossy().to_string();

        let mut command = cli_command();
        command.args([
            "--output",
            "json",
            "doctor",
            "--registry-dir",
            &registry_s,
            "--gateway-port",
            &port_s,
        ]);
        let adapters = [
            ("sigprobe", Some(setup.probe)),
            ("zprobe", setup.second_probe),
        ];
        for (name, body) in adapters {
            let Some(body) = body else { continue };
            let package = site.path().join(format!("meshy_dcc_{name}"));
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join("__init__.py"), body).unwrap();
            command.args(["--adapter-python", &format!("{name}={python}")]);
        }
        command
            .env("MESHY_DCC_REGISTRY_DIR", &registry_s)
            .env("MESHY_DCC_GATEWAY_PROFILES_FILE", &profiles_s)
            .env("PYTHONPATH", site.path())
            .env("MESHY_DCC_TEST_PROBE_RECORDS", &records)
            .env("MESHY_DCC_TEST_PAUSE", setup.pause)
            .env("MESHY_DCC_TEST_PAUSE_DIR", pauses.path())
            .env("TMPDIR", temp_root.path())
            .env_remove("MESHY_DCC_PYTHON_EXECUTABLE")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let dispositions = setup.dispositions.to_vec();
        let orphaned = setup.orphaned;
        // SAFETY: only async-signal-safe calls run between fork and exec.
        unsafe {
            command.pre_exec(move || {
                let grouped = if orphaned {
                    libc::setsid()
                } else {
                    libc::setpgid(0, 0)
                };
                if grouped < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                for &(signal, disposition) in &dispositions {
                    libc::signal(signal, disposition);
                }
                let no_core = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                libc::setrlimit(libc::RLIMIT_CORE, &no_core);
                Ok(())
            });
        }
        let doctor = command.spawn().unwrap();
        Some(Self {
            doctor,
            probe: Vec::new(),
            records,
            pauses,
            temp_root,
            _site: site,
            _registry: registry,
            _profiles: profiles,
        })
    }

    /// Wait until `path` holds what `read` accepts, while doctor runs.
    fn wait_for<T>(&mut self, path: &std::path::Path, read: impl Fn(String) -> Option<T>) -> T {
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(value) = std::fs::read_to_string(path).ok().and_then(&read) {
                return value;
            }
            if Instant::now() >= deadline || self.doctor.try_wait().unwrap().is_some() {
                self.abandon();
                panic!("{} was never written while doctor ran", path.display());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until the probe has recorded its processes.
    fn wait_for_records(&mut self) {
        let records = self.records.clone();
        self.probe = self.wait_for(&records, |text| {
            Some(
                text.lines()
                    .map(|line| {
                        let (pid, start) = line.split_once(' ').unwrap();
                        (pid.to_string(), start.to_string())
                    })
                    .collect(),
            )
        });
    }

    /// Wait until doctor has reached the pause `point` `count` times, and
    /// return what it logged each time.
    fn wait_for_pause(&mut self, point: &str, count: usize) -> Vec<String> {
        let log = self.pauses.path().join(point);
        self.wait_for(&log, |text| {
            let lines: Vec<String> = text.lines().map(str::to_string).collect();
            (lines.len() >= count).then_some(lines)
        })
    }

    /// Wait until doctor has started the probe and paused before registering
    /// it (the `launch` pause), and record the interpreter.
    fn wait_for_launch_pause(&mut self) {
        let pid = self.wait_for_pause("launch", 1).remove(0);
        let start = process_start(&pid);
        assert!(!start.is_empty(), "the started probe {pid} is already gone");
        self.probe = vec![(pid, start)];
    }

    /// PID the second probe recorded, if doctor started it.
    fn second_probe_started(&self) -> Option<String> {
        let mut path = self.records.clone().into_os_string();
        path.push("-zprobe");
        std::fs::read_to_string(path)
            .ok()
            .map(|pid| pid.trim().to_string())
    }

    /// Size of one of the probe's spool files, found under the temporary
    /// directory doctor was given.
    fn spool_len(&self, name: &str) -> u64 {
        let spool = std::fs::read_dir(self.temp_root.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .next()
            .expect("the probe has a spool");
        std::fs::metadata(spool.join(name)).unwrap().len()
    }

    fn send(&self, signal: i32) {
        // SAFETY: `kill` only signals the doctor process this test started.
        let sent = unsafe { libc::kill(self.doctor.id() as i32, signal) };
        assert_eq!(sent, 0, "signal {signal} could not be sent");
    }

    /// Wait until doctor is stopped, and return the signal that stopped it
    /// as its parent sees it: a shell reports a stop by SIGTSTP as
    /// `suspended`, and one by SIGSTOP as `suspended (signal)`.
    fn wait_for_stop(&mut self) -> i32 {
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut status = 0;
            // SAFETY: with WUNTRACED and WNOHANG this only reports a stop of
            // doctor; an exit it reaps fails the test below.
            let reported = unsafe {
                libc::waitpid(
                    self.doctor.id() as i32,
                    &mut status,
                    libc::WUNTRACED | libc::WNOHANG,
                )
            };
            if reported > 0 {
                assert!(
                    libc::WIFSTOPPED(status),
                    "doctor ended instead of stopping: {status:#x}"
                );
                return libc::WSTOPSIG(status);
            }
            if Instant::now() >= deadline {
                self.abandon();
                panic!("doctor was not stopped");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Fail if doctor is seen stopped, or ends, within `period` after
    /// `context`.
    fn assert_keeps_running(&mut self, period: std::time::Duration, context: &str) {
        use std::time::{Duration, Instant};

        let pid = self.doctor.id().to_string();
        let until = Instant::now() + period;
        while Instant::now() < until {
            if self.doctor.try_wait().unwrap().is_some() {
                self.abandon();
                panic!("doctor ended after {context}");
            }
            if process_state(&pid).starts_with('T') {
                self.abandon();
                panic!("doctor was stopped after {context}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait for doctor to exit and return its status and stdout.
    fn wait(&mut self) -> (std::process::ExitStatus, String) {
        self.wait_without_stopping(std::time::Duration::from_secs(30), None)
    }

    /// Wait up to `limit` for doctor to exit, and return its status and
    /// stdout. With `context`, fail as soon as doctor is seen stopped after
    /// it.
    fn wait_without_stopping(
        &mut self,
        limit: std::time::Duration,
        context: Option<&str>,
    ) -> (std::process::ExitStatus, String) {
        use std::io::Read;
        use std::time::{Duration, Instant};

        let pid = self.doctor.id().to_string();
        let deadline = Instant::now() + limit;
        let status = loop {
            if let Some(status) = self.doctor.try_wait().unwrap() {
                break status;
            }
            if let Some(context) = context
                && process_state(&pid).starts_with('T')
            {
                self.abandon();
                panic!("doctor was stopped after {context}");
            }
            if Instant::now() >= deadline {
                self.abandon();
                panic!("doctor did not exit within {limit:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut stdout = String::new();
        if let Some(mut pipe) = self.doctor.stdout.take() {
            let _ = pipe.read_to_string(&mut stdout);
        }
        (status, stdout)
    }

    /// Kill doctor and every recorded probe process still running, with its
    /// process group, once the test has failed.
    fn abandon(&mut self) {
        let _ = self.doctor.kill();
        for (pid, start) in &self.probe {
            if process_start(pid) == *start
                && let Ok(pid) = pid.parse::<i32>()
            {
                // SAFETY: signals only the recorded probe process and the
                // group it leads.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    /// Assert that the probe's processes and its output spool are gone.
    fn assert_probe_gone(&self, context: &str) {
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_secs(2);
        for (pid, start) in &self.probe {
            while process_start(pid) == *start {
                if Instant::now() >= deadline {
                    let _ = std::process::Command::new("kill")
                        .args(["-KILL", pid])
                        .status();
                    panic!("probe process {pid} outlived doctor after {context}");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let leftovers: Vec<_> = std::fs::read_dir(self.temp_root.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert!(
            leftovers.is_empty(),
            "the probe's spool outlived doctor after {context}: {leftovers:?}"
        );
    }
}

/// `field` of the probe for `dcc_type` in doctor's JSON `stdout`.
#[cfg(unix)]
fn probe_field(stdout: &str, dcc_type: &str, field: &str) -> serde_json::Value {
    let value: serde_json::Value = serde_json::from_str(stdout)
        .unwrap_or_else(|err| panic!("doctor did not emit JSON: {err}: {stdout}"));
    value["adapter_imports"]["probes"]
        .as_array()
        .and_then(|probes| probes.iter().find(|probe| probe["dcc_type"] == dcc_type))
        .unwrap_or_else(|| panic!("no probe for {dcc_type}: {value}"))[field]
        .clone()
}

/// Send doctor `signal` while its probe hangs, and return how doctor exited
/// once the probe's processes and spool are gone.
#[cfg(unix)]
fn signal_doctor_during_probe(signal: i32) -> Option<std::process::ExitStatus> {
    let mut doctor = ProbingDoctor::start(HANGING_PROBE, &[(signal, libc::SIG_DFL)])?;
    doctor.send(signal);
    let (status, _) = doctor.wait();
    doctor.assert_probe_gone(&format!("signal {signal}"));
    Some(status)
}

/// Ctrl-C stops the running probe, and doctor exits as cancelled.
#[cfg(unix)]
#[test]
fn interrupting_doctor_stops_the_running_adapter_probe() {
    let Some(status) = signal_doctor_during_probe(libc::SIGINT) else {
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

    let Some(status) = signal_doctor_during_probe(libc::SIGHUP) else {
        return;
    };
    assert_eq!(status.signal(), Some(libc::SIGHUP), "{status:?}");
}

/// Ctrl-\ stops the running probe, and doctor still ends by the signal.
#[cfg(unix)]
#[test]
fn quitting_doctor_stops_the_running_adapter_probe() {
    use std::os::unix::process::ExitStatusExt;

    let Some(status) = signal_doctor_during_probe(libc::SIGQUIT) else {
        return;
    };
    assert_eq!(status.signal(), Some(libc::SIGQUIT), "{status:?}");
}

/// SIGTERM stops the running probe, and doctor still ends by the signal.
#[cfg(unix)]
#[test]
fn terminating_doctor_stops_the_running_adapter_probe() {
    use std::os::unix::process::ExitStatusExt;

    let Some(status) = signal_doctor_during_probe(libc::SIGTERM) else {
        return;
    };
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
}

/// Two signals arriving together still leave nothing behind: the second
/// waits for the first one's cleanup instead of ending doctor halfway.
#[cfg(unix)]
#[test]
fn two_signals_at_once_still_stop_the_probe_and_remove_its_spool() {
    use std::os::unix::process::ExitStatusExt;

    for round in 0..3 {
        let Some(mut doctor) = ProbingDoctor::start(
            HANGING_PROBE,
            &[
                (libc::SIGHUP, libc::SIG_DFL),
                (libc::SIGTERM, libc::SIG_DFL),
            ],
        ) else {
            return;
        };
        doctor.send(libc::SIGHUP);
        doctor.send(libc::SIGTERM);
        let (status, _) = doctor.wait();
        assert!(
            matches!(status.signal(), Some(libc::SIGHUP | libc::SIGTERM)),
            "round {round}: {status:?}"
        );
        doctor.assert_probe_gone(&format!("SIGHUP and SIGTERM, round {round}"));
    }
}

/// A signal doctor was started with set to be ignored, as under `nohup`,
/// stays ignored while a probe runs: doctor finishes the probe and exits 0.
#[cfg(unix)]
#[test]
fn doctor_keeps_ignoring_signals_it_was_started_to_ignore() {
    for signal in [libc::SIGHUP, libc::SIGQUIT, libc::SIGTERM, libc::SIGTSTP] {
        let Some(mut doctor) = ProbingDoctor::start(FINISHING_PROBE, &[(signal, libc::SIG_IGN)])
        else {
            return;
        };
        doctor.send(signal);
        let (status, stdout) = doctor.wait();
        assert_eq!(status.code(), Some(0), "signal {signal}: {status:?}");
        assert_eq!(
            probe_field(&stdout, "sigprobe", "status"),
            "ok",
            "signal {signal}"
        );
        doctor.assert_probe_gone(&format!("an ignored signal {signal}"));
    }
}

/// A signal that lands after the probe has started but before it is
/// registered still stops it and removes its spool: the launch holds the
/// probe registry until then, and the signal's cleanup waits for it.
#[cfg(unix)]
#[test]
fn a_signal_during_probe_launch_still_stops_the_probe() {
    use std::os::unix::process::ExitStatusExt;

    for signal in [libc::SIGTERM, libc::SIGINT] {
        let Some(mut doctor) = ProbingDoctor::spawn(DoctorSetup {
            probe: HANGING_PROBE,
            dispositions: &[(signal, libc::SIG_DFL)],
            pause: "launch",
            ..DoctorSetup::default()
        }) else {
            return;
        };
        doctor.wait_for_launch_pause();
        doctor.send(signal);
        let (status, _) = doctor.wait();
        if signal == libc::SIGINT {
            assert_eq!(status.code(), Some(5), "{status:?}");
        } else {
            assert_eq!(status.signal(), Some(signal), "{status:?}");
        }
        doctor.assert_probe_gone(&format!("signal {signal} during the launch"));
    }
}

/// A signal that ends doctor during one probe keeps every later adapter from
/// being probed, even though doctor runs on for a moment after stopping the
/// probe (the `stopped` pause) before the signal ends it.
#[cfg(unix)]
#[test]
fn a_signal_during_one_probe_keeps_later_probes_from_starting() {
    use std::os::unix::process::ExitStatusExt;

    let Some(mut doctor) = ProbingDoctor::start_with(DoctorSetup {
        probe: HANGING_PROBE,
        second_probe: Some(SECOND_PROBE),
        dispositions: &[(libc::SIGTERM, libc::SIG_DFL)],
        pause: "stopped",
        ..DoctorSetup::default()
    }) else {
        return;
    };
    doctor.send(libc::SIGTERM);
    let (status, stdout) = doctor.wait();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(
        doctor.second_probe_started(),
        None,
        "the second probe started after SIGTERM"
    );
    // Doctor can finish its report while the signal's handler is paused;
    // the second adapter is then reported as not probed.
    if status.signal() != Some(libc::SIGTERM) {
        assert_eq!(
            probe_field(&stdout, "zprobe", "reason"),
            "probe_cancelled: meshy-dcc is exiting",
            "{status:?}"
        );
    }
    doctor.assert_probe_gone("SIGTERM during the first of two probes");
}

/// A signal that lands while a finished probe is cleaned up, after its spool
/// is removed and before it is unregistered (the `drop` pause), leaves no
/// spool behind: the spool goes first, and the probe registry is held until
/// the probe is unregistered.
#[cfg(unix)]
#[test]
fn a_signal_during_probe_cleanup_leaves_no_spool() {
    use std::os::unix::process::ExitStatusExt;

    let Some(mut doctor) = ProbingDoctor::start_with(DoctorSetup {
        probe: FINISHING_PROBE,
        dispositions: &[(libc::SIGTERM, libc::SIG_DFL)],
        pause: "drop",
        ..DoctorSetup::default()
    }) else {
        return;
    };
    doctor.wait_for_pause("drop", 1);
    doctor.send(libc::SIGTERM);
    let (status, stdout) = doctor.wait();
    // Doctor can finish its report before the signal's handler gets the
    // probe registry back and ends it.
    if status.signal() != Some(libc::SIGTERM) {
        assert_eq!(
            probe_field(&stdout, "sigprobe", "status"),
            "ok",
            "{status:?}"
        );
    }
    doctor.assert_probe_gone("SIGTERM during the probe's cleanup");
}

/// `ps` state of `pid`, such as `S`, `R` or `T` (stopped).
#[cfg(unix)]
fn process_state(pid: &str) -> String {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .expect("ps must run");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[cfg(unix)]
fn wait_until_stopped(pid: &str, what: &str) {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(5);
    while !process_state(pid).starts_with('T') {
        assert!(
            Instant::now() < deadline,
            "{what} (pid {pid}) was not stopped: {}",
            process_state(pid)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Ctrl-Z stops the probe's process group together with doctor, so the
/// probe makes no progress and its output stops growing while doctor is
/// stopped. Doctor stops as SIGTSTP's default action would, so a shell
/// reports it as suspended. Continuing doctor continues the probe, and the
/// time spent stopped does not count against the probe: the helper here is
/// stopped for longer than its 5 s grace and still delivers its report.
#[cfg(unix)]
#[test]
fn suspending_doctor_suspends_the_running_probe() {
    use std::time::Duration;

    let Some(mut doctor) = ProbingDoctor::start(
        SUSPENDABLE_PROBE,
        &[
            (libc::SIGTSTP, libc::SIG_DFL),
            (libc::SIGCONT, libc::SIG_DFL),
        ],
    ) else {
        return;
    };
    let helper = doctor.probe[0].0.clone();
    // Let doctor reap the interpreter, so the helper's grace is running.
    std::thread::sleep(Duration::from_millis(300));

    doctor.send(libc::SIGTSTP);
    assert_eq!(doctor.wait_for_stop(), libc::SIGTSTP);
    wait_until_stopped(&helper, "the probe's helper");
    let written = doctor.spool_len("stderr");
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(
        doctor.spool_len("stderr"),
        written,
        "the probe kept writing while doctor was stopped"
    );
    assert!(process_state(&helper).starts_with('T'));

    doctor.send(libc::SIGCONT);
    let (status, stdout) = doctor.wait();
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert_eq!(probe_field(&stdout, "sigprobe", "status"), "ok");
    assert_eq!(
        probe_field(&stdout, "sigprobe", "module_version"),
        "helper-final"
    );
    doctor.assert_probe_gone("Ctrl-Z and fg");
}

/// A second Ctrl-Z while doctor is stopped is dropped when doctor is
/// continued, as it is for any process that leaves SIGTSTP to its default
/// action: doctor and its probe keep running instead of stopping again.
/// Eight rounds on one doctor, since a mishandled second Ctrl-Z does not
/// show every time.
#[cfg(unix)]
#[test]
fn ctrl_z_while_stopped_does_not_stop_doctor_again() {
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;

    let Some(mut doctor) = ProbingDoctor::start(
        HANGING_PROBE,
        &[
            (libc::SIGTSTP, libc::SIG_DFL),
            (libc::SIGCONT, libc::SIG_DFL),
            (libc::SIGTERM, libc::SIG_DFL),
        ],
    ) else {
        return;
    };
    let interpreter = doctor.probe[0].0.clone();
    for round in 0..8 {
        doctor.send(libc::SIGTSTP);
        assert_eq!(doctor.wait_for_stop(), libc::SIGTSTP, "round {round}");
        doctor.send(libc::SIGTSTP);
        std::thread::sleep(Duration::from_millis(100));
        doctor.send(libc::SIGCONT);
        doctor.assert_keeps_running(
            Duration::from_millis(300),
            &format!("SIGTSTP while stopped, then SIGCONT, round {round}"),
        );
        assert!(
            !process_state(&interpreter).starts_with('T'),
            "the probe was left stopped, round {round}"
        );
    }
    doctor.send(libc::SIGTERM);
    let (status, _) = doctor.wait();
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
    doctor.assert_probe_gone("Ctrl-Z while stopped, eight times");
}

/// A termination signal that arrives while doctor is stopped, after a
/// second Ctrl-Z, ends doctor as soon as it is continued, with the probe
/// stopped and its spool removed. Five rounds, since a second Ctrl-Z that
/// is not dropped can still lose the race to the termination signal.
#[cfg(unix)]
#[test]
fn a_termination_signal_while_stopped_ends_doctor_once_continued() {
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;

    for round in 0..5 {
        let Some(mut doctor) = ProbingDoctor::start(
            HANGING_PROBE,
            &[
                (libc::SIGTSTP, libc::SIG_DFL),
                (libc::SIGCONT, libc::SIG_DFL),
                (libc::SIGTERM, libc::SIG_DFL),
            ],
        ) else {
            return;
        };
        doctor.send(libc::SIGTSTP);
        assert_eq!(doctor.wait_for_stop(), libc::SIGTSTP);
        doctor.send(libc::SIGTSTP);
        std::thread::sleep(Duration::from_millis(100));
        doctor.send(libc::SIGTERM);
        std::thread::sleep(Duration::from_millis(100));
        doctor.send(libc::SIGCONT);
        let (status, _) = doctor.wait_without_stopping(
            Duration::from_secs(5),
            Some(&format!(
                "SIGTSTP and SIGTERM while stopped, then SIGCONT, round {round}"
            )),
        );
        assert_eq!(
            status.signal(),
            Some(libc::SIGTERM),
            "round {round}: {status:?}"
        );
        doctor.assert_probe_gone(&format!("SIGTERM while stopped, round {round}"));
    }
}

/// Without job control nothing could continue a stopped doctor, so Ctrl-Z
/// does nothing there, as for any process that leaves SIGTSTP to its
/// default action: the kernel drops it in an orphaned process group.
#[cfg(unix)]
#[test]
fn ctrl_z_does_nothing_without_job_control() {
    use std::time::Duration;

    let Some(mut doctor) = ProbingDoctor::start_with(DoctorSetup {
        probe: FINISHING_PROBE,
        dispositions: &[
            (libc::SIGTSTP, libc::SIG_DFL),
            (libc::SIGCONT, libc::SIG_DFL),
        ],
        orphaned: true,
        ..DoctorSetup::default()
    }) else {
        return;
    };
    doctor.send(libc::SIGTSTP);
    let (status, stdout) =
        doctor.wait_without_stopping(Duration::from_secs(15), Some("SIGTSTP without job control"));
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert_eq!(probe_field(&stdout, "sigprobe", "status"), "ok");
    doctor.assert_probe_gone("Ctrl-Z without job control");
}

/// No probe starts while Ctrl-Z has doctor stopped. Ctrl-Z arrives while
/// the next launch is held before it takes the probe registry (the
/// `before-launch` pause); the handler holds the registry from finding no
/// running probe (the `suspend` pause) until doctor is continued.
#[cfg(unix)]
#[test]
fn no_probe_starts_while_ctrl_z_stops_doctor() {
    use std::time::Duration;

    let Some(mut doctor) = ProbingDoctor::start_with(DoctorSetup {
        probe: FINISHING_PROBE,
        second_probe: Some(SECOND_PROBE),
        dispositions: &[
            (libc::SIGTSTP, libc::SIG_DFL),
            (libc::SIGCONT, libc::SIG_DFL),
        ],
        pause: "before-launch,suspend",
        ..DoctorSetup::default()
    }) else {
        return;
    };
    // The first probe is done and the second launch is held; Ctrl-Z lands
    // halfway through that hold.
    doctor.wait_for_pause("before-launch", 2);
    std::thread::sleep(Duration::from_millis(500));
    doctor.send(libc::SIGTSTP);
    assert_eq!(doctor.wait_for_stop(), libc::SIGTSTP);
    std::thread::sleep(Duration::from_secs(1));
    let started_while_stopped = doctor.second_probe_started();
    doctor.send(libc::SIGCONT);
    assert_eq!(
        started_while_stopped, None,
        "the second probe started while doctor was stopped"
    );
    let (status, stdout) = doctor.wait();
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert_eq!(probe_field(&stdout, "zprobe", "status"), "ok");
    assert!(doctor.second_probe_started().is_some());
    doctor.assert_probe_gone("Ctrl-Z between two probes");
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
