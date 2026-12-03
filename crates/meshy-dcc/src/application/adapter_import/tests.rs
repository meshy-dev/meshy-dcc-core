use super::*;
use std::io::Write;

const SEARCH_PATH_ENV: &str = "PYTHONPATH";
const WRITER_PID_ENV: &str = "MESHY_DCC_TEST_PROBE_WRITER_PID";
const WRITER_IDENTITY_ENV: &str = "MESHY_DCC_TEST_PROBE_WRITER_IDENTITY";
const WRITER_READY_ENV: &str = "MESHY_DCC_TEST_PROBE_WRITER_READY";
const WRITER_FIXTURE_MODULE: &str = "meshy_dcc_inherited_fixture";
const WRITER_FIXTURE_DISTRIBUTION: &str = "meshy-dcc-inherited-fixture";
/// Interpreter budget for the inherited-writer tests: room for a loaded
/// machine to start Python twice, short enough to keep the suite quick.
const WRITER_TEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest a probe with `WRITER_TEST_TIMEOUT` may take, with slack for the
/// final poll and bookkeeping.
const WRITER_TEST_BUDGET: Duration = Duration::from_secs(10 + 5 + 5 + 2);
const WRITER_EXIT_WAIT: Duration = Duration::from_secs(2);

/// Write a stand-in interpreter path. Probe output drives the assertions,
/// so the file only has to exist and be spawnable as a script.
fn fake_python(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let mut file = std::fs::File::create(&path).unwrap();
    writeln!(file, "# stand-in interpreter for probe tests").unwrap();
    path
}

/// Write `<dir>/<package>/__init__.py` with `body`.
fn write_package(dir: &Path, package: &str, body: &str) {
    let package = dir.join(package);
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("__init__.py"), body).unwrap();
}

#[test]
fn module_name_normalises_distribution_names() {
    assert_eq!(module_name("meshy-dcc-maya"), "meshy_dcc_maya");
    assert_eq!(module_name("meshy_dcc_3dsmax"), "meshy_dcc_3dsmax");
    assert_eq!(module_name("meshy-dcc-PowerPoint"), "meshy_dcc_powerpoint");
}

#[test]
fn target_without_interpreter_is_unavailable_not_failure() {
    let target = AdapterImportTarget {
        dcc_type: "maya".to_string(),
        module: "meshy_dcc_maya".to_string(),
        distribution: "meshy-dcc-maya".to_string(),
        python: None,
        python_source: None,
    };
    let probe = probe_target(&target);
    assert_eq!(probe["status"], "unavailable");
    assert_eq!(probe["reason"], "no_interpreter");
    assert!(!probe_status(&probe).is_failure());
    assert!(
        probe["hint"]
            .as_str()
            .unwrap()
            .contains(PYTHON_EXECUTABLE_ENV)
    );
}

#[test]
fn unlaunchable_interpreter_reports_unavailable() {
    let target = AdapterImportTarget {
        dcc_type: "maya".to_string(),
        module: "meshy_dcc_maya".to_string(),
        distribution: "meshy-dcc-maya".to_string(),
        python: Some(PathBuf::from("/__definitely_missing__/python")),
        python_source: Some("cli_override".to_string()),
    };
    let probe = probe_target(&target);
    assert_eq!(probe["status"], "unavailable");
    assert!(
        probe["reason"]
            .as_str()
            .unwrap()
            .starts_with("interpreter_not_launchable")
    );
    assert!(!probe_status(&probe).is_failure());
}

#[test]
fn observed_dcc_types_deduplicates_by_normalised_key() {
    let inventory = json!({
        "instances": [
            {"dcc_type": "maya"},
            {"dcc_type": "Maya"},
            {"dcc_type": "3dsmax"},
            {"dcc_type": ""},
            {"instance_id": "no-dcc-type"},
        ]
    });
    assert_eq!(observed_dcc_types(Some(&inventory)), vec!["maya", "3dsmax"]);
}

#[test]
fn probe_reports_missing_when_dist_and_module_are_absent() {
    let python = std::env::var_os("PYTHON").unwrap_or_else(|| "python3".into());
    let target = AdapterImportTarget {
        dcc_type: "maya".to_string(),
        module: "meshy_dcc_maya_definitely_absent".to_string(),
        distribution: "meshy-dcc-maya-definitely-absent".to_string(),
        python: Some(PathBuf::from(python)),
        python_source: Some("cli_override".to_string()),
    };
    let probe = probe_target(&target);
    if probe["status"] == "unavailable" {
        // No interpreter on this machine; the contract under test is that a
        // missing interpreter is never graded as an adapter failure.
        assert!(!probe_status(&probe).is_failure());
        return;
    }
    assert_eq!(probe["status"], "missing");
    assert_eq!(probe["imported"], false);
    assert_eq!(probe["error_type"], "ModuleNotFoundError");
}

#[test]
fn grade_classifies_dist_present_but_import_failed() {
    let mut report = Map::new();
    report.insert("imported".to_string(), json!(false));
    report.insert("dist_version".to_string(), json!("0.9.2"));
    assert_eq!(grade(&report), AdapterImportStatus::Unimportable);

    let mut absent = Map::new();
    absent.insert("imported".to_string(), json!(false));
    assert_eq!(grade(&absent), AdapterImportStatus::Missing);

    let mut mismatch = Map::new();
    mismatch.insert("imported".to_string(), json!(true));
    mismatch.insert("dist_version".to_string(), json!("0.9.2"));
    mismatch.insert("module_version".to_string(), json!("0.9.1"));
    assert_eq!(grade(&mismatch), AdapterImportStatus::VersionMismatch);

    let mut ok = Map::new();
    ok.insert("imported".to_string(), json!(true));
    ok.insert("dist_version".to_string(), json!("0.9.2"));
    ok.insert("module_version".to_string(), json!("0.9.2"));
    assert_eq!(grade(&ok), AdapterImportStatus::Ok);
}

/// Locate a real interpreter for tests that need one.
fn real_python() -> Option<PathBuf> {
    for var in ["PYTHON", "PYTHON3"] {
        if let Some(path) = std::env::var_os(var).filter(|value| !value.is_empty()) {
            return Some(PathBuf::from(path));
        }
    }
    for candidate in ["python3", "python"] {
        let Ok(out) = Command::new(candidate)
            .arg("-c")
            .arg("import sys; sys.stdout.write(sys.executable)")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    None
}

#[test]
fn probe_script_runs_on_a_real_interpreter() {
    // Guards the py37-compatible probe script itself against the standard
    // library `json` module, which every supported interpreter can import.
    let Some(python) = real_python() else {
        eprintln!("skipping: no python interpreter available");
        return;
    };
    let report = run_probe(&python, "json", "json", PROBE_TIMEOUT, &[])
        .expect("a real interpreter must produce a readable probe report");
    assert_eq!(report["imported"], true);
    assert!(report["python_version"].as_str().unwrap().starts_with("3."));
}

/// Output larger than any OS pipe buffer must not stall the probe, and the
/// report that follows it must still come back.
#[test]
fn probe_reads_a_child_that_floods_stderr() {
    let Some(python) = real_python() else {
        eprintln!("skipping: no python interpreter available");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "meshy_dcc_noisy_fixture",
        &format!(
            "import sys\nsys.stderr.write('x' * {})\nsys.stderr.flush()\n__version__ = '7.0.0'\n",
            1024 * 1024
        ),
    );

    let report = run_probe(
        &python,
        "meshy_dcc_noisy_fixture",
        "meshy-dcc-noisy-fixture",
        PROBE_TIMEOUT,
        &[(SEARCH_PATH_ENV, dir.path())],
    )
    .expect("noisy adapter output must not stall the probe");
    assert_eq!(report["imported"], true);
    assert_eq!(report["module_version"], "7.0.0");
}

/// A stream past the capture limit is cut off instead of being read into
/// memory, and the probe says why.
#[test]
fn probe_rejects_output_above_the_capture_limit() {
    let Some(python) = real_python() else {
        eprintln!("skipping: no python interpreter available");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "meshy_dcc_flood_fixture",
        &format!(
            "import sys\nsys.stderr.write('x' * {})\nsys.stderr.flush()\n__version__ = '7.0.0'\n",
            PROBE_OUTPUT_LIMIT + 1024 * 1024
        ),
    );

    let error = run_probe(
        &python,
        "meshy_dcc_flood_fixture",
        "meshy-dcc-flood-fixture",
        PROBE_TIMEOUT,
        &[(SEARCH_PATH_ENV, dir.path())],
    )
    .unwrap_err();
    assert_eq!(error, "probe_output_limit_exceeded");
}

#[test]
fn overrides_opt_in_dcc_types_without_live_instances() {
    let mut overrides = BTreeMap::new();
    overrides.insert("maya".to_string(), PathBuf::from("/opt/maya/bin/mayapy"));
    let request = AdapterImportRequest {
        inventory: None,
        python_overrides: overrides,
        catalog: Some(PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/pip-adapter-catalog.yml"
        ))),
    };
    let (targets, catalog_error) = resolve_targets(&request);
    assert_eq!(catalog_error, None);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].dcc_type, "maya");
    assert_eq!(targets[0].module, "meshy_dcc_maya");
    assert_eq!(targets[0].python_source.as_deref(), Some("cli_override"));
}

/// An explicit catalog that cannot be loaded must be reported, not silently
/// downgraded to the `meshy-dcc-<dcc_type>` naming convention.
#[test]
fn explicit_catalog_load_failure_is_reported() {
    let mut overrides = BTreeMap::new();
    overrides.insert("maya".to_string(), PathBuf::from("/opt/maya/bin/mayapy"));
    let request = AdapterImportRequest {
        inventory: None,
        python_overrides: overrides,
        catalog: Some(PathBuf::from("/__definitely_missing__/catalog.yml")),
    };
    let (targets, catalog_error) = resolve_targets(&request);
    assert!(catalog_error.is_some(), "load failure should be surfaced");
    assert_eq!(targets.len(), 1);
    // Falls back to the naming convention so the probe still runs.
    assert_eq!(targets[0].module, "meshy_dcc_maya");
}

#[test]
fn summary_counts_failures() {
    let mut overrides = BTreeMap::new();
    let dir = tempfile::tempdir().unwrap();
    let python = fake_python(dir.path(), "fake-python");
    overrides.insert("maya".to_string(), python);
    let request = AdapterImportRequest {
        inventory: None,
        python_overrides: overrides,
        catalog: None,
    };
    let summary = probe_adapters(&request);
    assert_eq!(summary["total"], 1);
    assert_eq!(summary["unavailable"], 1);
    assert_eq!(summary["failures"], 0);
    assert!(!has_failures(&summary));
}

/// How the inherited-writer fixture behaves once its helper has started.
#[derive(Clone, Copy)]
enum WriterMode {
    /// The interpreter exits at once; the helper prints the final report
    /// 0.4 s later and exits. Killing the tree when the interpreter exits
    /// would lose that report.
    Finite,
    /// The interpreter exits at once without a report; the helper never
    /// finishes.
    HungWriter,
    /// The interpreter reports and exits normally; the helper never finishes,
    /// like a service an adapter starts on import.
    HungWriterAfterReport,
    /// Neither the interpreter nor the helper finishes.
    HungInterpreter,
}

/// A fixture adapter whose import starts a helper that inherits the probe's
/// stdout and stderr, the way a host's background process would. The helper
/// records its PID, an identity that survives PID reuse, and a ready marker.
struct WriterFixture {
    // Declared first so it drops, stopping a leftover helper, before the
    // directory holding its records is removed.
    _guard: WriterGuard,
    dir: tempfile::TempDir,
    python: PathBuf,
    pid_path: PathBuf,
    identity_path: PathBuf,
    ready_path: PathBuf,
}

impl WriterFixture {
    fn new(mode: WriterMode) -> Option<Self> {
        let python = real_python()?;
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join(WRITER_FIXTURE_MODULE);
        std::fs::create_dir_all(&package).unwrap();
        let writer = match mode {
            WriterMode::Finite => {
                "import json, time\ntime.sleep(0.4)\nprint(json.dumps({'imported': True, 'module_version': 'writer-final'}))\n"
            }
            WriterMode::HungWriter
            | WriterMode::HungWriterAfterReport
            | WriterMode::HungInterpreter => {
                "import sys, time\nprint('writer-out', flush=True)\nprint('writer-err', file=sys.stderr, flush=True)\ntime.sleep(30)\n"
            }
        };
        std::fs::write(package.join("writer.py"), writer).unwrap();
        let tail = match mode {
            WriterMode::Finite | WriterMode::HungWriter => "sys.exit(0)",
            WriterMode::HungWriterAfterReport => "__version__ = '5.0.0'",
            WriterMode::HungInterpreter => "time.sleep(30)",
        };
        std::fs::write(
            package.join("__init__.py"),
            format!(
                r#"import os, subprocess, sys, time
writer = subprocess.Popen(
    [sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "writer.py")],
    stdin=subprocess.DEVNULL,
)
if sys.platform == "win32":
    import ctypes

    class FILETIME(ctypes.Structure):
        _fields_ = [("low", ctypes.c_uint32), ("high", ctypes.c_uint32)]

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenProcess.restype = ctypes.c_void_p
    kernel32.GetProcessTimes.argtypes = [ctypes.c_void_p] + [ctypes.POINTER(FILETIME)] * 4
    kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
    process = kernel32.OpenProcess(0x1000, False, writer.pid)
    if not process:
        raise ctypes.WinError(ctypes.get_last_error())
    times = [FILETIME() for _ in range(4)]
    try:
        if not kernel32.GetProcessTimes(process, *[ctypes.byref(t) for t in times]):
            raise ctypes.WinError(ctypes.get_last_error())
    finally:
        kernel32.CloseHandle(process)
    identity = str((times[0].high << 32) | times[0].low)
else:
    identity = subprocess.check_output(
        ["ps", "-o", "lstart=", "-p", str(writer.pid)], universal_newlines=True
    ).strip()
for name, value in (("{IDENTITY}", identity), ("{PID}", str(writer.pid)), ("{READY}", "ready")):
    with open(os.environ[name], "w") as handle:
        handle.write(value)
{tail}
"#,
                IDENTITY = WRITER_IDENTITY_ENV,
                PID = WRITER_PID_ENV,
                READY = WRITER_READY_ENV,
            ),
        )
        .unwrap();
        let pid_path = dir.path().join("writer.pid");
        let identity_path = dir.path().join("writer.identity");
        let ready_path = dir.path().join("writer.ready");
        Some(Self {
            _guard: WriterGuard {
                pid_path: pid_path.clone(),
                identity_path: identity_path.clone(),
            },
            dir,
            python,
            pid_path,
            identity_path,
            ready_path,
        })
    }

    fn probe(&self) -> Result<Map<String, Value>, String> {
        self.probe_with(|path| std::fs::metadata(path))
    }

    fn probe_with(
        &self,
        spool_metadata: impl Fn(&Path) -> std::io::Result<Metadata>,
    ) -> Result<Map<String, Value>, String> {
        run_probe_with_spool_check(
            &self.python,
            WRITER_FIXTURE_MODULE,
            WRITER_FIXTURE_DISTRIBUTION,
            WRITER_TEST_TIMEOUT,
            &[
                (SEARCH_PATH_ENV, self.dir.path()),
                (WRITER_PID_ENV, &self.pid_path),
                (WRITER_IDENTITY_ENV, &self.identity_path),
                (WRITER_READY_ENV, &self.ready_path),
            ],
            spool_metadata,
        )
    }

    /// The helper's PID and identity, once the fixture has recorded them.
    fn writer(&self) -> (u32, String) {
        assert!(
            self.ready_path.exists(),
            "the fixture never started its helper"
        );
        let pid = std::fs::read_to_string(&self.pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let identity = std::fs::read_to_string(&self.identity_path).unwrap();
        (pid, identity.trim().to_string())
    }
}

/// Stops the helper if a test leaves it running, matching its recorded
/// identity first so a reused PID is never signalled.
struct WriterGuard {
    pid_path: PathBuf,
    identity_path: PathBuf,
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        let pid = std::fs::read_to_string(&self.pid_path)
            .ok()
            .and_then(|pid| pid.trim().parse::<u32>().ok());
        let identity = std::fs::read_to_string(&self.identity_path).ok();
        if let (Some(pid), Some(identity)) = (pid, identity)
            && writer_alive(pid, identity.trim())
        {
            stop_writer(pid);
        }
    }
}

/// Whether the process `pid` is still running and is the recorded helper.
/// `ps` keeps listing a process until it is reaped, so an exited helper only
/// disappears once it is fully gone.
#[cfg(unix)]
fn writer_alive(pid: u32, identity: &str) -> bool {
    let output = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .expect("ps must run to check the helper");
    String::from_utf8_lossy(&output.stdout).trim() == identity
}

#[cfg(windows)]
fn writer_alive(pid: u32, identity: &str) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    // SAFETY: the handle is checked before use and closed exactly once below.
    let process = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if process.is_null() {
        return false;
    }
    let empty = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut creation, mut exit, mut kernel, mut user) = (empty, empty, empty, empty);
    // SAFETY: `process` is live and every out-parameter is a writable FILETIME.
    let timed =
        unsafe { GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) } != 0;
    // SAFETY: a zero timeout only samples whether the live handle is signalled.
    let running = unsafe { WaitForSingleObject(process, 0) } == WAIT_TIMEOUT;
    // SAFETY: `process` was opened above and is not used after this call.
    unsafe { CloseHandle(process) };
    let started = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
    timed && running && started.to_string() == identity
}

#[cfg(unix)]
fn stop_writer(pid: u32) {
    // SAFETY: the caller matched the helper's identity just before this call.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
}

#[cfg(windows)]
fn stop_writer(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

    // SAFETY: the handle is checked before use and closed exactly once.
    unsafe {
        let process = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !process.is_null() {
            TerminateProcess(process, 1);
            CloseHandle(process);
        }
    }
}

fn assert_writer_exited(fixture: &WriterFixture) {
    let (pid, identity) = fixture.writer();
    let deadline = Instant::now() + WRITER_EXIT_WAIT;
    while writer_alive(pid, &identity) {
        assert!(
            Instant::now() < deadline,
            "the inherited writer (pid {pid}) outlived the probe"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// A helper that inherited the interpreter's output and finishes on its own
/// is waited for, so a report it writes after the interpreter exits counts.
#[test]
fn probe_waits_for_a_finite_inherited_writer() {
    let Some(fixture) = WriterFixture::new(WriterMode::Finite) else {
        eprintln!("skipping: no python interpreter available");
        return;
    };
    let started = Instant::now();
    let report = fixture
        .probe()
        .expect("the probe must finish once its helper exits");
    let elapsed = started.elapsed();

    assert_eq!(report["imported"], true);
    assert_eq!(report["module_version"], "writer-final");
    assert_writer_exited(&fixture);
    assert!(elapsed < WRITER_TEST_BUDGET, "elapsed: {elapsed:?}");
}

/// The interpreter exits without a report and leaves a helper holding its
/// stdout and stderr open forever. The probe must still end within its
/// budget, report a timeout, and leave no helper behind.
#[test]
fn probe_timeout_stops_a_hung_inherited_writer() {
    let Some(fixture) = WriterFixture::new(WriterMode::HungWriter) else {
        eprintln!("skipping: no python interpreter available");
        return;
    };
    let started = Instant::now();
    let error = fixture.probe().unwrap_err();
    let elapsed = started.elapsed();

    assert!(
        error.starts_with("probe_timed_out_after_"),
        "unexpected result: {error}"
    );
    assert_writer_exited(&fixture);
    assert!(elapsed < WRITER_TEST_BUDGET, "elapsed: {elapsed:?}");
}

/// A helper that outlives a successful import, like a service the adapter
/// starts, is stopped after the grace, and the interpreter's report is still
/// graded instead of being lost to a timeout.
#[test]
fn probe_keeps_the_report_when_a_helper_outlives_the_interpreter() {
    let Some(fixture) = WriterFixture::new(WriterMode::HungWriterAfterReport) else {
        eprintln!("skipping: no python interpreter available");
        return;
    };
    let started = Instant::now();
    let report = fixture
        .probe()
        .expect("the interpreter's report must survive a lingering helper");
    let elapsed = started.elapsed();

    assert_eq!(report["imported"], true);
    assert_eq!(report["module_version"], "5.0.0");
    assert_writer_exited(&fixture);
    assert!(elapsed < WRITER_TEST_BUDGET, "elapsed: {elapsed:?}");
}

/// An interpreter that never returns from the import is stopped together
/// with the helper it started.
#[test]
fn probe_timeout_stops_a_hung_interpreter_and_its_writer() {
    let Some(fixture) = WriterFixture::new(WriterMode::HungInterpreter) else {
        eprintln!("skipping: no python interpreter available");
        return;
    };
    let started = Instant::now();
    let error = fixture.probe().unwrap_err();
    let elapsed = started.elapsed();

    assert_eq!(
        error,
        format!("probe_timed_out_after_{}s", WRITER_TEST_TIMEOUT.as_secs())
    );
    assert_writer_exited(&fixture);
    assert!(elapsed < WRITER_TEST_BUDGET, "elapsed: {elapsed:?}");
}

/// A spool that cannot be inspected ends the probe at once, and only after
/// the helper holding the output has been stopped.
#[test]
fn probe_spool_query_failure_stops_the_tree_before_reporting() {
    let Some(fixture) = WriterFixture::new(WriterMode::HungWriter) else {
        eprintln!("skipping: no python interpreter available");
        return;
    };
    let started = Instant::now();
    let error = fixture
        .probe_with(|path| {
            if fixture.ready_path.exists() {
                Err(std::io::Error::other("injected metadata failure"))
            } else {
                std::fs::metadata(path)
            }
        })
        .unwrap_err();
    let elapsed = started.elapsed();

    assert!(
        error.starts_with("probe_failed: output spool query failed:"),
        "error: {error}"
    );
    assert_writer_exited(&fixture);
    assert!(
        elapsed < WRITER_TEST_TIMEOUT,
        "a spool failure must not wait out the probe budget: {elapsed:?}"
    );
}

/// The spool directory and its files can be read by this user only, even
/// when the temporary directory itself is shared.
#[cfg(unix)]
#[test]
fn probe_spool_is_private_to_the_user() {
    use std::os::unix::fs::PermissionsExt;

    let Some(python) = real_python() else {
        eprintln!("skipping: no python interpreter available");
        return;
    };
    let seen = std::sync::Mutex::new(Vec::new());
    run_probe_with_spool_check(&python, "json", "json", PROBE_TIMEOUT, &[], |path| {
        let mode = |path: &Path| {
            std::fs::metadata(path).map(|metadata| metadata.permissions().mode() & 0o777)
        };
        let directory = mode(path.parent().expect("a spool file has a directory"))?;
        seen.lock()
            .unwrap()
            .push(format!("{directory:o}/{:o}", mode(path)?));
        std::fs::metadata(path)
    })
    .expect("a real interpreter must produce a readable probe report");

    let seen = seen.into_inner().unwrap();
    assert!(!seen.is_empty(), "the spools were never checked");
    assert!(
        seen.iter().all(|modes| modes == "700/600"),
        "spool directory/file modes: {seen:?}"
    );
}

/// A process the probe cannot show to be stopped is reported as
/// `probe_cleanup_unconfirmed`, together with the reason it was being
/// stopped. Here a helper leaves the probe's process group and starts a
/// child that rejoins it; the helper never reaps that child once it is
/// killed, so the group never empties.
#[cfg(unix)]
#[test]
fn probe_reports_cleanup_it_cannot_confirm() {
    let Some(python) = real_python() else {
        eprintln!("skipping: no python interpreter available");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("meshy_dcc_unreaped_fixture");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("outside.py"),
        r#"import os, subprocess, sys, time
os.setpgid(0, 0)
child = "import os, sys, time\nos.setpgid(0, int(sys.argv[1]))\nopen(sys.argv[2], 'w').close()\ntime.sleep(30)\n"
subprocess.Popen([sys.executable, "-c", child, sys.argv[1], sys.argv[2]], stdin=subprocess.DEVNULL)
time.sleep(30)
"#,
    )
    .unwrap();
    std::fs::write(
        package.join("__init__.py"),
        format!(
            r#"import os, subprocess, sys, time
outside = os.path.join(os.path.dirname(os.path.abspath(__file__)), "outside.py")
rejoined = os.environ["{READY}"]
helper = subprocess.Popen([sys.executable, outside, str(os.getpgid(0)), rejoined], stdin=subprocess.DEVNULL)
identity = subprocess.check_output(["ps", "-o", "lstart=", "-p", str(helper.pid)], universal_newlines=True).strip()
for name, value in (("{IDENTITY}", identity), ("{PID}", str(helper.pid))):
    with open(os.environ[name], "w") as handle:
        handle.write(value)
deadline = time.time() + 5
while not os.path.exists(rejoined) and time.time() < deadline:
    time.sleep(0.05)
sys.exit(0)
"#,
            IDENTITY = WRITER_IDENTITY_ENV,
            PID = WRITER_PID_ENV,
            READY = WRITER_READY_ENV,
        ),
    )
    .unwrap();
    let pid_path = dir.path().join("outside.pid");
    let identity_path = dir.path().join("outside.identity");
    let rejoined_path = dir.path().join("rejoined");
    // Stops the helper outside the group, which lets the zombie be reaped.
    let _guard = WriterGuard {
        pid_path: pid_path.clone(),
        identity_path: identity_path.clone(),
    };

    let started = Instant::now();
    let error = run_probe(
        &python,
        "meshy_dcc_unreaped_fixture",
        "meshy-dcc-unreaped-fixture",
        WRITER_TEST_TIMEOUT,
        &[
            (SEARCH_PATH_ENV, dir.path()),
            (WRITER_PID_ENV, &pid_path),
            (WRITER_IDENTITY_ENV, &identity_path),
            (WRITER_READY_ENV, &rejoined_path),
        ],
    )
    .unwrap_err();
    let elapsed = started.elapsed();

    assert!(
        rejoined_path.exists(),
        "the child never rejoined the probe's group"
    );
    assert!(
        error.starts_with("probe_cleanup_unconfirmed: probe_timed_out_after_"),
        "unexpected result: {error}"
    );
    assert!(elapsed < WRITER_TEST_BUDGET, "elapsed: {elapsed:?}");
}
