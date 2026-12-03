//! Adapter import probing for `meshy-dcc doctor`.
//!
//! A DCC adapter can be *installed* and still be unusable: the classic case is
//! an editable install whose source checkout was deleted, which leaves a
//! `*.dist-info` behind so distribution metadata keeps reporting the package as
//! installed while `import <module>` raises `ModuleNotFoundError`. Nothing in
//! `doctor` surfaced that, so a broken install was reported as `status: ok`.
//!
//! This module runs one real import probe per DCC type in the interpreter that
//! is expected to host that adapter and grades the result:
//!
//! * `ok` — importable and, when both sides report one, versions agree.
//! * `missing` — no distribution metadata and no importable module.
//! * `unimportable` — distribution metadata present but the import failed.
//! * `version_mismatch` — importable, but module and distribution disagree.
//! * `unavailable` — the probe itself could not run (no interpreter configured,
//!   interpreter not launchable, probe timed out, or probe output unreadable).
//!   This is never treated as an adapter failure; it only says the check could
//!   not be made.
//!
//! Interpreter selection is explicit on purpose. Guessing an ambient `python`
//! would probe an interpreter that never hosts the adapter and report a false
//! `missing`, which is exactly the noise this check must not add.
//!
//! Each probe runs in its own process group (Unix) or Job Object (Windows)
//! and writes its output to size-checked files in a private temporary
//! directory. Its run time is bounded, including the time to stop every
//! process left in that group or job.

use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::mem::size_of;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
#[cfg(windows)]
use std::os::windows::process::CommandExt as _;

use meshy_dcc_catalog::CatalogEntry;
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::install::InstallService;
use crate::domain::install::normalized_dcc_key;

/// Environment variable naming the interpreter that hosts the adapters.
///
/// Mirrors `meshy_dcc_core.constants.ENV_PYTHON_EXECUTABLE`, already honoured by
/// `build_sidecar_command`. Duplicated here so the CLI stays import-free.
pub const PYTHON_EXECUTABLE_ENV: &str = "MESHY_DCC_PYTHON_EXECUTABLE";

/// Ceiling for the interpreter to import the adapter and exit.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long, once the interpreter has exited, helpers that inherited its
/// output may keep it open, in case one of them is still writing.
const PROBE_WRITER_GRACE: Duration = Duration::from_secs(5);
/// How long stopping and reaping the probe's processes may take. A probe
/// therefore ends within `PROBE_TIMEOUT` plus both graces.
const PROBE_CLEANUP_GRACE: Duration = Duration::from_secs(5);
/// Most bytes kept from each output stream. Spools are sampled every
/// `PROBE_POLL_INTERVAL`, so a fast writer can briefly pass this before the
/// probe stops it; it bounds what is read into memory, not the disk write.
const PROBE_OUTPUT_LIMIT: u64 = 4 * 1024 * 1024;
/// Poll interval for interpreter exit, spool sizes and cleanup.
const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Reason reported when the probe's processes could not be shown to be gone.
const PROBE_CLEANUP_UNCONFIRMED: &str = "probe_cleanup_unconfirmed";

/// Result of one adapter import probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterImportStatus {
    /// Importable; versions agree or are not comparable.
    Ok,
    /// Neither distribution metadata nor an importable module was found.
    Missing,
    /// Distribution metadata claims the adapter is installed but importing it failed.
    Unimportable,
    /// Importable, but the module version differs from the distribution version.
    VersionMismatch,
    /// The probe could not be executed at all.
    Unavailable,
}

impl AdapterImportStatus {
    /// Whether this grade is evidence of a broken adapter install.
    ///
    /// `Unavailable` is deliberately excluded: an unrun probe is not a failing
    /// adapter, and reporting it as one would re-introduce false negatives.
    #[must_use]
    pub fn is_failure(self) -> bool {
        matches!(
            self,
            Self::Missing | Self::Unimportable | Self::VersionMismatch
        )
    }
}

/// One DCC type to probe, with everything needed to run the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterImportTarget {
    /// Canonical DCC type (e.g. `maya`).
    pub dcc_type: String,
    /// Importable module name (e.g. `meshy_dcc_maya`).
    pub module: String,
    /// Distribution name (e.g. `meshy-dcc-maya`).
    pub distribution: String,
    /// Interpreter to probe with, when one could be resolved.
    pub python: Option<PathBuf>,
    /// Where the interpreter came from, for operator-facing output.
    pub python_source: Option<String>,
}

/// Request describing the adapters `doctor` should probe.
#[derive(Debug, Clone, Default)]
pub struct AdapterImportRequest {
    /// Live registry inventory, as produced by `local_registry`.
    pub inventory: Option<Value>,
    /// Explicit `dcc_type=path` interpreter overrides from the CLI.
    pub python_overrides: BTreeMap<String, PathBuf>,
    /// Explicit catalog path; `None` uses the bundled release catalog.
    pub catalog: Option<PathBuf>,
}

/// Run every adapter import probe and summarise the outcome.
#[must_use]
pub fn probe_adapters(request: &AdapterImportRequest) -> Value {
    let (targets, catalog_error) = resolve_targets(request);
    let mut probes = Vec::with_capacity(targets.len());
    let mut failures = 0_usize;
    let mut unavailable = 0_usize;

    for target in targets {
        let probe = probe_target(&target);
        let status = probe_status(&probe);
        if status.is_failure() {
            failures += 1;
        } else if status == AdapterImportStatus::Unavailable {
            unavailable += 1;
        }
        probes.push(probe);
    }

    let mut summary = json!({
        "total": probes.len(),
        "failures": failures,
        "unavailable": unavailable,
        "python_executable_env": PYTHON_EXECUTABLE_ENV,
        "probes": probes,
    });
    if let Some(error) = catalog_error {
        summary["catalog_error"] = json!(error);
    }
    summary
}

/// Whether any probe found a broken adapter install.
#[must_use]
pub fn has_failures(summary: &Value) -> bool {
    summary
        .get("failures")
        .and_then(Value::as_u64)
        .is_some_and(|failures| failures > 0)
}

/// Build the probe targets from registry observations and operator overrides.
///
/// Only DCC types with a registered instance are probed implicitly. Probing
/// every catalog DCC type would run the check against hosts that are not
/// present and drown the real signal in `missing` rows.
fn resolve_targets(request: &AdapterImportRequest) -> (Vec<AdapterImportTarget>, Option<String>) {
    let env_python = std::env::var_os(PYTHON_EXECUTABLE_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);

    // Load the catalog once and reuse it: parsing it per target would repeat
    // the work N times and hide the load error behind each individual target.
    let (catalog_entries, catalog_error) = load_catalog_entries(request.catalog.as_deref());

    let mut by_key: BTreeMap<String, AdapterImportTarget> = BTreeMap::new();
    for dcc_type in observed_dcc_types(request.inventory.as_ref()) {
        if let Some(target) = build_target(
            &dcc_type,
            catalog_entries.as_deref(),
            &request.python_overrides,
            env_python.as_ref(),
        ) {
            by_key.insert(normalized_dcc_key(&dcc_type), target);
        }
    }

    // Explicit overrides opt a DCC type in even with no live instance, so an
    // operator can audit an adapter before opening the host.
    for dcc_type in request.python_overrides.keys() {
        let key = normalized_dcc_key(dcc_type);
        if by_key.contains_key(&key) {
            continue;
        }
        if let Some(target) = build_target(
            dcc_type,
            catalog_entries.as_deref(),
            &request.python_overrides,
            env_python.as_ref(),
        ) {
            by_key.insert(key, target);
        }
    }
    (by_key.into_values().collect(), catalog_error)
}

/// Load adapter catalog entries once, surfacing the error for an explicit path.
///
/// `load_from_file` maps a missing path to an empty entry list (that behaviour
/// is relied on elsewhere), so an operator typo would silently degrade every
/// probe to the `meshy-dcc-<dcc_type>` naming convention. Check the path here so
/// the failure is visible in the summary instead of hiding behind the fallback.
fn load_catalog_entries(catalog: Option<&Path>) -> (Option<Vec<CatalogEntry>>, Option<String>) {
    if let Some(path) = catalog.filter(|path| !path.exists()) {
        return (
            None,
            Some(format!("adapter catalog not found: {}", path.display())),
        );
    }
    match InstallService::bundled().catalog_entries(catalog) {
        Ok(entries) => (Some(entries), None),
        Err(err) => (None, Some(err.to_string())),
    }
}

fn build_target(
    dcc_type: &str,
    catalog_entries: Option<&[CatalogEntry]>,
    overrides: &BTreeMap<String, PathBuf>,
    env_python: Option<&PathBuf>,
) -> Option<AdapterImportTarget> {
    let key = normalized_dcc_key(dcc_type);
    if key.is_empty() {
        return None;
    }
    let (distribution, module, catalog_python) = adapter_names(dcc_type, catalog_entries);
    // A DCC-specific interpreter outranks the global one. `MESHY_DCC_PYTHON_EXECUTABLE`
    // names a single interpreter, so using it for every registered DCC type would
    // probe e.g. Blender inside mayapy and report a healthy adapter as `missing`.
    let (python, python_source) = if let Some(path) = python_path_of(overrides, &key) {
        (Some(path), Some("cli_override".to_string()))
    } else if let Some(path) = catalog_python {
        (Some(path), Some("catalog_python_path".to_string()))
    } else if let Some(path) = env_python {
        (Some(path.clone()), Some(PYTHON_EXECUTABLE_ENV.to_string()))
    } else {
        (None, None)
    };

    Some(AdapterImportTarget {
        dcc_type: dcc_type.to_string(),
        module,
        distribution,
        python,
        python_source,
    })
}

/// DCC types observed in the local registry inventory, de-duplicated.
fn observed_dcc_types(inventory: Option<&Value>) -> Vec<String> {
    let Some(instances) = inventory
        .and_then(|value| value.get("instances"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut seen = Vec::new();
    for instance in instances {
        let Some(dcc_type) = instance.get("dcc_type").and_then(Value::as_str) else {
            continue;
        };
        let dcc_type = dcc_type.trim();
        if dcc_type.is_empty() {
            continue;
        }
        let key = normalized_dcc_key(dcc_type);
        if seen
            .iter()
            .any(|existing: &String| normalized_dcc_key(existing) == key)
        {
            continue;
        }
        seen.push(dcc_type.to_string());
    }
    seen
}

/// Resolve distribution name, module name, and catalog interpreter for a DCC type.
///
/// Falls back to the `meshy_dcc_<dcc_type>` convention when the catalog has no
/// matching adapter entry, so unlisted or custom DCC types are still probed.
fn adapter_names(
    dcc_type: &str,
    catalog_entries: Option<&[CatalogEntry]>,
) -> (String, String, Option<PathBuf>) {
    let key = normalized_dcc_key(dcc_type);
    let fallback_distribution = format!("meshy-dcc-{dcc_type}");
    let Some(entries) = catalog_entries else {
        let module = module_name(&fallback_distribution);
        return (fallback_distribution, module, None);
    };

    for entry in entries.iter().filter(|entry| {
        entry
            .tags
            .iter()
            .any(|tag| tag.eq_ignore_ascii_case("adapter"))
    }) {
        if !entry.dcc.iter().any(|dcc| normalized_dcc_key(dcc) == key) {
            continue;
        }
        let source = entry
            .install
            .as_ref()
            .and_then(|install| install.pip_package.clone())
            .filter(|package| !package.trim().is_empty())
            .unwrap_or_else(|| entry.name.clone());
        let module = entry
            .install
            .as_ref()
            .and_then(|install| install.entry_point.clone())
            .and_then(|entry_point| entry_point.split(':').next().map(str::to_string))
            .map(|module| module.trim().to_string())
            .filter(|module| !module.is_empty() && !module.contains(' '))
            .unwrap_or_else(|| module_name(&source));
        let python = entry
            .install
            .as_ref()
            .and_then(|install| install.python_path.clone())
            .filter(|path| !path.trim().is_empty())
            .map(PathBuf::from);
        return (source, module, python);
    }

    let module = module_name(&fallback_distribution);
    (fallback_distribution, module, None)
}

/// Convert a distribution name to its importable module name.
fn module_name(distribution: &str) -> String {
    let mut module = String::with_capacity(distribution.len());
    for ch in distribution.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            module.push(ch.to_ascii_lowercase());
        } else {
            module.push('_');
        }
    }
    module
}

/// Look up an explicit interpreter override, matching on the normalized DCC key.
fn python_path_of(overrides: &BTreeMap<String, PathBuf>, key: &str) -> Option<PathBuf> {
    overrides
        .iter()
        .find(|(dcc_type, _)| normalized_dcc_key(dcc_type) == key)
        .map(|(_, path)| path.clone())
}

/// Run one interpreter probe and grade the result.
fn probe_target(target: &AdapterImportTarget) -> Value {
    let mut probe = json!({
        "dcc_type": target.dcc_type,
        "module": target.module,
        "distribution": target.distribution,
        "python": target.python,
        "python_source": target.python_source,
    });
    let obj = probe
        .as_object_mut()
        .expect("adapter import probe is a JSON object");

    let Some(python) = target.python.as_ref() else {
        obj.insert(
            "status".to_string(),
            json!(AdapterImportStatus::Unavailable),
        );
        obj.insert("reason".to_string(), json!("no_interpreter"));
        obj.insert(
            "hint".to_string(),
            json!(format!(
                "Set {PYTHON_EXECUTABLE_ENV} or pass --adapter-python {}=<python> to probe this adapter in its host interpreter.",
                target.dcc_type
            )),
        );
        return probe;
    };

    match run_probe(
        python,
        &target.module,
        &target.distribution,
        PROBE_TIMEOUT,
        &[],
    ) {
        Ok(report) => {
            let status = grade(&report);
            obj.extend(report);
            obj.insert("status".to_string(), json!(status));
        }
        Err(reason) => {
            obj.insert(
                "status".to_string(),
                json!(AdapterImportStatus::Unavailable),
            );
            obj.insert("reason".to_string(), json!(reason));
        }
    }
    probe
}

/// Grade a probe report using the distribution and import observations.
fn grade(report: &Map<String, Value>) -> AdapterImportStatus {
    let imported = report
        .get("imported")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let installed = report.get("dist_version").and_then(Value::as_str).is_some()
        || report.get("dist_source").and_then(Value::as_str).is_some();
    if !imported {
        return if installed {
            AdapterImportStatus::Unimportable
        } else {
            AdapterImportStatus::Missing
        };
    }
    let dist_version = report.get("dist_version").and_then(Value::as_str);
    let module_version = report.get("module_version").and_then(Value::as_str);
    match (dist_version, module_version) {
        (Some(dist), Some(module)) if dist != module => AdapterImportStatus::VersionMismatch,
        _ => AdapterImportStatus::Ok,
    }
}

/// Read back the status recorded on a probe row.
fn probe_status(probe: &Value) -> AdapterImportStatus {
    probe
        .get("status")
        .and_then(Value::as_str)
        .and_then(|status| match status {
            "ok" => Some(AdapterImportStatus::Ok),
            "missing" => Some(AdapterImportStatus::Missing),
            "unimportable" => Some(AdapterImportStatus::Unimportable),
            "version_mismatch" => Some(AdapterImportStatus::VersionMismatch),
            "unavailable" => Some(AdapterImportStatus::Unavailable),
            _ => None,
        })
        .unwrap_or(AdapterImportStatus::Unavailable)
}

/// Spawn `<python> -c <script> <module> <distribution>` and parse its JSON report.
///
/// Output goes to files in a private temporary directory, not to pipes. A
/// pipe read only finishes when every holder of its write end has exited, so
/// a helper that inherited the interpreter's stdout or stderr (a host's
/// background service, for example) kept `doctor` waiting forever. A file
/// needs no reader, and its size is checked while the probe runs so a flood
/// is stopped instead of read into memory.
///
/// `timeout` bounds the interpreter; `env` adds command-scoped variables for
/// tests. Production passes `PROBE_TIMEOUT` and no variables.
fn run_probe(
    python: &Path,
    module: &str,
    distribution: &str,
    timeout: Duration,
    env: &[(&str, &Path)],
) -> Result<Map<String, Value>, String> {
    run_probe_with_spool_check(python, module, distribution, timeout, env, |path| {
        std::fs::metadata(path)
    })
}

/// `run_probe` with the spool size query as a parameter, so a test can make
/// it fail; production always passes `std::fs::metadata`.
fn run_probe_with_spool_check(
    python: &Path,
    module: &str,
    distribution: &str,
    timeout: Duration,
    env: &[(&str, &Path)],
    spool_metadata: impl Fn(&Path) -> std::io::Result<Metadata>,
) -> Result<Map<String, Value>, String> {
    let started = Instant::now();
    let interpreter_deadline = Deadline::after(timeout);
    let timed_out = |deadline: &Deadline| {
        format!(
            "probe_timed_out_after_{}s",
            deadline.at.duration_since(started).as_secs()
        )
    };

    let mut command = Command::new(python);
    command
        .envs(env.iter().copied())
        .arg("-c")
        .arg(PROBE_SCRIPT)
        .arg(module)
        .arg(distribution)
        .stdin(Stdio::null());
    let mut tree = ProbeChildTree::launch(&mut command)?;
    let stdout_path = tree.spool.path().join("stdout");
    let stderr_path = tree.spool.path().join("stderr");

    let check_spools = |tree: &mut ProbeChildTree| -> Result<(), String> {
        for path in [stdout_path.as_path(), stderr_path.as_path()] {
            let failure = match spool_metadata(path) {
                Ok(metadata) if metadata.len() <= PROBE_OUTPUT_LIMIT => continue,
                Ok(_) => "probe_output_limit_exceeded".to_string(),
                Err(err) => format!("probe_failed: output spool query failed: {err}"),
            };
            return Err(tree.stop_with(failure));
        }
        Ok(())
    };

    let status = loop {
        match tree.child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if !interpreter_deadline.passed() => {}
            Ok(None) => return Err(tree.stop_with(timed_out(&interpreter_deadline))),
            Err(err) => return Err(tree.stop_with(format!("probe_failed: {err}"))),
        }
        check_spools(&mut tree)?;
        thread::sleep(PROBE_POLL_INTERVAL);
    };

    // A helper that inherited the interpreter's output may still be writing
    // to it, so give the group or job a short grace to empty. One that keeps
    // running, such as a service the adapter starts on import, is stopped,
    // and the report the interpreter already wrote still counts.
    let writer_deadline = Deadline::after(PROBE_WRITER_GRACE);
    let mut writers_stopped = None;
    loop {
        check_spools(&mut tree)?;
        match tree.has_members() {
            Ok(false) => break,
            Ok(true) if !writer_deadline.passed() => thread::sleep(PROBE_POLL_INTERVAL),
            Ok(true) => {
                let reason = timed_out(&writer_deadline);
                if !tree.stop() {
                    return Err(format!("{PROBE_CLEANUP_UNCONFIRMED}: {reason}"));
                }
                writers_stopped = Some(reason);
                break;
            }
            Err(err) => return Err(tree.stop_with(format!("probe_failed: {err}"))),
        }
    }
    // The group is empty, so its ID may be reused and is no longer
    // signalled; the spool stays registered for cleanup until it is read.
    tree.group_emptied();

    let stdout_text = read_spool(&stdout_path)?;
    let stderr_text = read_spool(&stderr_path)?;
    let Some(line) = stdout_text
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))
    else {
        if let Some(reason) = writers_stopped {
            return Err(reason);
        }
        let detail = first_line(stderr_text.trim()).unwrap_or("no output");
        return Err(if status.success() {
            format!("probe_output_unreadable: {detail}")
        } else {
            format!("probe_exited_{status}: {detail}")
        });
    };
    serde_json::from_str(line.trim())
        .map_err(|err| format!("probe_output_unreadable: {err}"))
        .and_then(|value: Value| match value {
            Value::Object(map) => Ok(map),
            _ => Err("probe_output_unreadable: expected a JSON object".to_string()),
        })
}

/// A deadline that moves by the time `meshy-dcc` spends stopped by job
/// control, so a probe continued with `fg` keeps the time it had left.
struct Deadline {
    at: Instant,
    suspended_before: Duration,
}

impl Deadline {
    fn after(duration: Duration) -> Self {
        Self {
            at: Instant::now() + duration,
            suspended_before: suspended_time(),
        }
    }

    fn passed(&self) -> bool {
        let suspended = suspended_time().saturating_sub(self.suspended_before);
        Instant::now() >= self.at + suspended
    }
}

/// Create the probe's private spool and point `command`'s stdout and stderr
/// at it.
fn open_spool(command: &mut Command) -> Result<tempfile::TempDir, String> {
    let spool = private_spool_dir()
        .map_err(|err| format!("probe_failed: output spool unavailable: {err}"))?;
    let stdout = create_spool_file(&spool.path().join("stdout"))
        .map_err(|err| format!("probe_failed: stdout spool unavailable: {err}"))?;
    let stderr = create_spool_file(&spool.path().join("stderr"))
        .map_err(|err| format!("probe_failed: stderr spool unavailable: {err}"))?;
    command.stdout(stdout).stderr(stderr);
    Ok(spool)
}

/// A temporary directory only this user can open.
#[cfg(unix)]
fn private_spool_dir() -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
}

/// A temporary directory under the user's own temporary folder.
#[cfg(windows)]
fn private_spool_dir() -> std::io::Result<tempfile::TempDir> {
    tempfile::tempdir()
}

/// Create a new spool file only this user can read (0600 on Unix).
fn create_spool_file(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Probe launches and the paths that end `meshy-dcc` share this lock, so a
/// signal either keeps a probe from starting or waits until the started
/// probe can be stopped: registered with its spool on Unix, inside its
/// kill-on-close Job Object on Windows.
struct ProbeRegistry {
    /// Set once `meshy-dcc` is ending; no probe starts after that.
    shutting_down: bool,
    /// The probe that is running. Its process group is not the terminal's
    /// foreground group, so signals from the terminal never reach it.
    #[cfg(unix)]
    running: Option<RunningProbe>,
}

static PROBES: Mutex<ProbeRegistry> = Mutex::new(ProbeRegistry {
    shutting_down: false,
    #[cfg(unix)]
    running: None,
});

fn probe_registry() -> MutexGuard<'static, ProbeRegistry> {
    PROBES.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(unix)]
struct RunningProbe {
    process_group: i32,
    /// False once the group has been seen empty: its ID may then be reused,
    /// so it is not signalled again.
    group_live: bool,
    spool: PathBuf,
}

/// Reason given for a probe that was not started because `meshy-dcc` is
/// ending.
const PROBE_CANCELLED: &str = "probe_cancelled: meshy-dcc is exiting";

/// Keep any further probe from starting and, on Unix, kill the processes of
/// the probe that is running, if any, and remove its output spool. Called
/// when a signal ends `meshy-dcc`, since exiting skips the probe's own
/// cleanup. On Windows this only waits until a probe being launched is
/// inside its Job Object, which stops its processes when `meshy-dcc` exits;
/// its spool can be left behind.
pub fn stop_running_probe() {
    {
        // Hold the lock until the cleanup is done, so a second signal's task
        // waits here instead of ending the process halfway through it.
        let mut registry = probe_registry();
        registry.shutting_down = true;
        #[cfg(unix)]
        {
            if let Some(probe) = registry.running.take() {
                if probe.group_live {
                    // SAFETY: a negative PID signals only the probe's own group.
                    unsafe { libc::kill(-probe.process_group, libc::SIGKILL) };
                }
                let _ = std::fs::remove_dir_all(probe.spool);
            }
        }
    }
    #[cfg(debug_assertions)]
    test_pause("stopped", "");
}

/// Time `meshy-dcc` has spent stopped by job control (Ctrl-Z), including a
/// stop in progress.
#[cfg(unix)]
struct Suspension {
    total: Duration,
    since: Option<Instant>,
}

#[cfg(unix)]
static SUSPENSION: Mutex<Suspension> = Mutex::new(Suspension {
    total: Duration::ZERO,
    since: None,
});

fn suspended_time() -> Duration {
    #[cfg(unix)]
    {
        let suspension = SUSPENSION.lock().unwrap_or_else(PoisonError::into_inner);
        suspension.total
            + suspension
                .since
                .map_or(Duration::ZERO, |since| since.elapsed())
    }
    #[cfg(windows)]
    {
        Duration::ZERO
    }
}

/// Let the probe follow `meshy-dcc` through the signals the terminal sends
/// to its foreground process group, which the probe has left: SIGHUP
/// (terminal closed), SIGQUIT (`Ctrl-\`) and SIGTERM stop it, and SIGTSTP
/// (Ctrl-Z) suspends it with `meshy-dcc`. Ctrl-C is handled in `main` for
/// every command.
///
/// Registered once, when the first probe starts, so commands that never run
/// a probe keep their own handling of these signals (the in-process gateway
/// drains on SIGTERM). A signal `meshy-dcc` was started with set to be
/// ignored, as `nohup` and the background jobs of non-interactive shells
/// leave SIGHUP and SIGQUIT, is not registered and stays ignored. Once the
/// probe is stopped, a termination signal's default action is restored and
/// the signal raised again, so `meshy-dcc` ends exactly as it would have
/// without a probe. Needs a Tokio runtime; without one, nothing is
/// registered.
#[cfg(unix)]
fn handle_signals_for_probes() {
    use tokio::signal::unix::{SignalKind, signal};

    static REGISTERED: std::sync::Once = std::sync::Once::new();
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    REGISTERED.call_once(|| {
        let _context = runtime.enter();
        for kind in [
            SignalKind::hangup(),
            SignalKind::quit(),
            SignalKind::terminate(),
        ] {
            if signal_is_ignored(kind.as_raw_value()) {
                continue;
            }
            let Ok(mut received) = signal(kind) else {
                continue;
            };
            runtime.spawn(async move {
                if received.recv().await.is_some() {
                    stop_running_probe();
                    let signal = kind.as_raw_value();
                    // SAFETY: restoring the default action and raising the
                    // signal again only ends this process as the signal would.
                    unsafe {
                        libc::signal(signal, libc::SIG_DFL);
                        libc::raise(signal);
                    }
                }
            });
        }
        if !signal_is_ignored(libc::SIGTSTP)
            && let Ok(mut received) = signal(SignalKind::from_raw(libc::SIGTSTP))
        {
            runtime.spawn(async move {
                while received.recv().await.is_some() {
                    suspend_with_probe();
                }
            });
        }
    });
}

/// Stop the running probe's group together with `meshy-dcc` on Ctrl-Z, and
/// continue it when `meshy-dcc` is continued. While `meshy-dcc` is stopped,
/// nothing enforces the probe's limits, so it must not keep running.
///
/// The registry lock is held from choosing the group until the group is
/// continued, so no probe can start between that choice and `meshy-dcc`
/// stopping. Holding it while stopped is safe: every thread stops with the
/// process, and a launch simply waits until `meshy-dcc` is continued.
#[cfg(unix)]
fn suspend_with_probe() {
    let registry = probe_registry();
    let group = registry
        .running
        .as_ref()
        .filter(|probe| probe.group_live)
        .map(|probe| probe.process_group);
    #[cfg(debug_assertions)]
    test_pause("suspend", "");
    if let Some(group) = group {
        // SAFETY: a negative PID signals only the probe's own group.
        unsafe { libc::kill(-group, libc::SIGSTOP) };
    }
    SUSPENSION
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .since = Some(Instant::now());
    stop_as_sigtstp_would();
    if let Some(group) = group {
        // SAFETY: the registry is still held, so this is the same group.
        unsafe { libc::kill(-group, libc::SIGCONT) };
    }
    drop(registry);
    let mut suspension = SUSPENSION.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(since) = suspension.since.take() {
        suspension.total += since.elapsed();
    }
}

/// Stop this process the way SIGTSTP's default action does, then put the
/// installed handler back. Unlike SIGSTOP, the default action is skipped
/// where nothing could continue the process (an orphaned process group, as
/// under `ssh -t` or `docker exec -it`), a further SIGTSTP that arrives
/// while stopped is discarded when the process is continued, and a shell
/// reports the job as suspended. If the handler cannot be switched, Ctrl-Z
/// is ignored rather than risking a stop nothing can undo.
#[cfg(unix)]
fn stop_as_sigtstp_would() {
    // SAFETY: an all-zero `sigaction` is valid (empty mask, no flags); only
    // the handler is set.
    let mut default: libc::sigaction = unsafe { std::mem::zeroed() };
    default.sa_sigaction = libc::SIG_DFL;
    let mut installed = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: every pointer is valid for the call that receives it, and the
    // saved action is put back exactly as it was.
    unsafe {
        if libc::sigaction(libc::SIGTSTP, &default, installed.as_mut_ptr()) != 0 {
            return;
        }
        libc::raise(libc::SIGTSTP);
        libc::sigaction(libc::SIGTSTP, installed.as_ptr(), std::ptr::null_mut());
    }
}

/// Whether `signal` is currently set to be ignored. A failed query counts as
/// not ignored.
#[cfg(unix)]
fn signal_is_ignored(signal: i32) -> bool {
    let mut current = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: a null new action only reads the current one into `current`.
    let queried = unsafe { libc::sigaction(signal, std::ptr::null(), current.as_mut_ptr()) } == 0;
    // SAFETY: zero-initialised, and filled in by a successful query.
    queried && unsafe { current.assume_init() }.sa_sigaction == libc::SIG_IGN
}

/// Test hook (debug builds only). `MESHY_DCC_TEST_PAUSE` lists points,
/// comma-separated, at which to pause for one second; at each, `detail` is
/// first appended as a line to a file named after the point in
/// `MESHY_DCC_TEST_PAUSE_DIR`. A test can then signal `meshy-dcc` inside a
/// window that is otherwise microseconds long.
#[cfg(debug_assertions)]
fn test_pause(point: &str, detail: impl std::fmt::Display) {
    use std::io::Write as _;

    let Some(points) = std::env::var_os("MESHY_DCC_TEST_PAUSE") else {
        return;
    };
    if !points
        .to_string_lossy()
        .split(',')
        .any(|listed| listed == point)
    {
        return;
    }
    if let Some(dir) = std::env::var_os("MESHY_DCC_TEST_PAUSE_DIR")
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(Path::new(&dir).join(point))
    {
        let _ = writeln!(file, "{detail}");
    }
    thread::sleep(Duration::from_secs(1));
}

/// A probe interpreter and every process it starts inside its own process
/// group (Unix) or Job Object (Windows), with the spool it writes to. A
/// helper that deliberately leaves the group, for example with `setsid`, is
/// outside what this can stop.
struct ProbeChildTree {
    child: Child,
    spool: tempfile::TempDir,
    #[cfg(unix)]
    process_group: i32,
    #[cfg(windows)]
    job: OwnedHandle,
}

impl ProbeChildTree {
    /// Create the probe's spool and start `command` writing to it as the
    /// leader of a new process group, registered for `stop_running_probe`.
    /// The registry lock is held from before the spool exists until the
    /// probe is registered, so no signal can end `meshy-dcc` in between.
    #[cfg(unix)]
    fn launch(command: &mut Command) -> Result<Self, String> {
        handle_signals_for_probes();
        #[cfg(debug_assertions)]
        test_pause("before-launch", "");
        let mut registry = probe_registry();
        if registry.shutting_down {
            return Err(PROBE_CANCELLED.to_string());
        }
        let spool = open_spool(command)?;
        let child = command
            .process_group(0)
            .spawn()
            .map_err(|err| format!("interpreter_not_launchable: {err}"))?;
        #[cfg(debug_assertions)]
        test_pause("launch", child.id());
        let process_group = child.id() as i32;
        registry.running = Some(RunningProbe {
            process_group,
            group_live: true,
            spool: spool.path().to_path_buf(),
        });
        Ok(Self {
            child,
            spool,
            process_group,
        })
    }

    /// Create the probe's spool and start `command` suspended, put it in a
    /// kill-on-close Job Object, then let it run, so nothing it starts can be
    /// created outside the job. The registry lock is held until the child is
    /// in the job, so a Ctrl-C that ends `meshy-dcc` waits for that instead
    /// of leaving the child suspended outside the job.
    #[cfg(windows)]
    fn launch(command: &mut Command) -> Result<Self, String> {
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        #[cfg(debug_assertions)]
        test_pause("before-launch", "");
        let registry = probe_registry();
        if registry.shutting_down {
            return Err(PROBE_CANCELLED.to_string());
        }
        let spool = open_spool(command)?;
        let mut child = command
            .creation_flags(CREATE_SUSPENDED)
            .spawn()
            .map_err(|err| format!("interpreter_not_launchable: {err}"))?;
        #[cfg(debug_assertions)]
        test_pause("launch", child.id());
        let job = match assign_probe_job(&child) {
            Ok(job) => job,
            Err(err) => {
                // The child never ran, so it is the whole tree.
                let _ = child.kill();
                let deadline = Instant::now() + PROBE_CLEANUP_GRACE;
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => return Err(err),
                        Ok(None) if Instant::now() < deadline => thread::sleep(PROBE_POLL_INTERVAL),
                        Ok(None) | Err(_) => {
                            return Err(format!("{PROBE_CLEANUP_UNCONFIRMED}: {err}"));
                        }
                    }
                }
            }
        };
        drop(registry);
        let mut tree = Self { child, spool, job };
        match resume_probe_process(&tree.child) {
            Ok(()) => Ok(tree),
            Err(err) => Err(tree.stop_with(err)),
        }
    }

    /// Record that the group has been seen empty, so `stop_running_probe`
    /// no longer signals its ID but still removes the spool.
    #[cfg(unix)]
    fn group_emptied(&self) {
        let mut registry = probe_registry();
        if let Some(probe) = registry
            .running
            .as_mut()
            .filter(|probe| probe.process_group == self.process_group)
        {
            probe.group_live = false;
        }
    }

    /// The Job Object needs no bookkeeping once it is empty.
    #[cfg(windows)]
    fn group_emptied(&self) {}

    /// Stop the tree and return `reason`, prefixed with
    /// `probe_cleanup_unconfirmed` when the tree may still be running.
    fn stop_with(&mut self, reason: String) -> String {
        if self.stop() {
            reason
        } else {
            format!("{PROBE_CLEANUP_UNCONFIRMED}: {reason}")
        }
    }

    /// Kill every process in the group or job, then wait up to
    /// `PROBE_CLEANUP_GRACE` for proof that the interpreter is reaped and
    /// nothing is left.
    fn stop(&mut self) -> bool {
        // Windows refuses to terminate an empty job, so the result of this
        // call is not evidence; the observations below are.
        self.kill_members();
        let _ = self.child.kill();
        let deadline = Deadline::after(PROBE_CLEANUP_GRACE);
        loop {
            match (self.child.try_wait(), self.has_members()) {
                (Ok(Some(_)), Ok(false)) => return true,
                (Ok(_), Ok(_)) if !deadline.passed() => thread::sleep(PROBE_POLL_INTERVAL),
                _ => return false,
            }
        }
    }

    #[cfg(unix)]
    fn kill_members(&self) {
        // SAFETY: a negative PID signals only the group created for this child.
        unsafe { libc::kill(-self.process_group, libc::SIGKILL) };
    }

    #[cfg(windows)]
    fn kill_members(&self) {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;

        // SAFETY: `job` is an owned, live Job Object handle.
        unsafe { TerminateJobObject(self.job.as_raw_handle() as HANDLE, 1) };
    }

    /// Whether any process, the interpreter included until it is reaped, is
    /// still in the group or job.
    #[cfg(unix)]
    fn has_members(&self) -> std::io::Result<bool> {
        // SAFETY: signal 0 only checks the group; nothing is sent.
        if unsafe { libc::kill(-self.process_group, 0) } == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ESRCH) => Ok(false),
            // macOS answers EPERM for a group whose remaining members are all
            // zombies waiting to be reaped, so they still count as present.
            Some(libc::EPERM) => Ok(true),
            _ => Err(error),
        }
    }

    #[cfg(windows)]
    fn has_members(&self) -> std::io::Result<bool> {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject,
        };

        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the buffer and its size match the requested information class.
        let queried = unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle() as HANDLE,
                JobObjectBasicAccountingInformation,
                &mut accounting as *mut _ as *mut _,
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        if queried == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(accounting.ActiveProcesses > 0)
    }
}

impl Drop for ProbeChildTree {
    /// Remove the spool before the probe is unregistered, under the registry
    /// lock, so a signal that ends `meshy-dcc` never finds it unregistered
    /// while it still exists.
    fn drop(&mut self) {
        #[cfg(unix)]
        let mut registry = probe_registry();
        let _ = std::fs::remove_dir_all(self.spool.path());
        #[cfg(debug_assertions)]
        test_pause("drop", "");
        #[cfg(unix)]
        {
            // Unregister only this probe, never one that started later.
            if registry
                .running
                .as_ref()
                .is_some_and(|probe| probe.process_group == self.process_group)
            {
                registry.running = None;
            }
        }
    }
}

/// Create a kill-on-close Job Object and confirm that `child` is in it.
#[cfg(windows)]
fn assign_probe_job(child: &Child) -> Result<OwnedHandle, String> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    // SAFETY: null name and security attributes request an unnamed private job.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(format!(
            "interpreter_not_launchable: job creation failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: CreateJobObjectW returned a valid handle that nothing else owns;
    // `OwnedHandle` closes it on every early return below.
    let job = unsafe { OwnedHandle::from_raw_handle(job as _) };
    let raw_job = job.as_raw_handle() as HANDLE;
    let process = child.as_raw_handle() as HANDLE;

    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the pointer and size match the requested information class.
    let configured = unsafe {
        SetInformationJobObject(
            raw_job,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const _,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if configured == 0 {
        return Err(format!(
            "interpreter_not_launchable: job configuration failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: both handles are live for the duration of the call.
    if unsafe { AssignProcessToJobObject(raw_job, process) } == 0 {
        return Err(format!(
            "interpreter_not_launchable: job assignment failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut in_job = 0;
    // SAFETY: both handles are live and `in_job` is a writable BOOL.
    if unsafe { IsProcessInJob(process, raw_job, &mut in_job) } == 0 {
        return Err(format!(
            "interpreter_not_launchable: job assignment check failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    if in_job == 0 {
        return Err("interpreter_not_launchable: probe is not in its job".to_string());
    }
    Ok(job)
}

/// Resume the single thread of a child created suspended.
///
/// The standard library closes the primary thread handle after spawning, so
/// the thread is found through a snapshot of the child's threads.
#[cfg(windows)]
fn resume_probe_process(child: &Child) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    // SAFETY: the snapshot handle is checked before it is wrapped and used.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(format!(
            "interpreter_not_launchable: thread snapshot failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: ownership of the unique snapshot handle moves to `OwnedHandle`.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot as _) };
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..THREADENTRY32::default()
    };
    let mut thread_id = None;
    // SAFETY: `entry` is writable and `dwSize` describes it.
    let mut found = unsafe { Thread32First(snapshot.as_raw_handle() as _, &mut entry) } != 0;
    while found {
        if entry.th32OwnerProcessID == child.id() {
            if thread_id.is_some() {
                return Err(
                    "interpreter_not_launchable: suspended probe has several threads".to_string(),
                );
            }
            thread_id = Some(entry.th32ThreadID);
        }
        // SAFETY: `entry` stays valid for the next snapshot record.
        found = unsafe { Thread32Next(snapshot.as_raw_handle() as _, &mut entry) } != 0;
    }
    let Some(thread_id) = thread_id else {
        return Err("interpreter_not_launchable: probe thread not found".to_string());
    };
    // SAFETY: the thread ID came from a live snapshot of the suspended child.
    let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id) };
    if thread.is_null() {
        return Err(format!(
            "interpreter_not_launchable: probe thread could not be opened: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `thread` is a live handle opened with suspend/resume rights.
    let previous_count = unsafe { ResumeThread(thread) };
    let result = if previous_count == u32::MAX {
        Err(format!(
            "interpreter_not_launchable: probe thread could not be resumed: {}",
            std::io::Error::last_os_error()
        ))
    } else if previous_count == 0 {
        Err("interpreter_not_launchable: probe thread was not suspended".to_string())
    } else {
        Ok(())
    };
    // SAFETY: `thread` is not wrapped elsewhere and is closed exactly once.
    unsafe { CloseHandle(thread) };
    result
}

/// Read an output spool once its process tree is gone, keeping at most
/// `PROBE_OUTPUT_LIMIT` bytes.
fn read_spool(path: &Path) -> Result<String, String> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(PROBE_OUTPUT_LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|err| format!("probe_output_unreadable: {err}"))?;
    if bytes.len() as u64 > PROBE_OUTPUT_LIMIT {
        return Err("probe_output_limit_exceeded".to_string());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn first_line(text: &str) -> Option<&str> {
    text.lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
}

/// Python 3.7-compatible import probe.
///
/// Constraints: no walrus operator, no `importlib.metadata` assumption (3.8+),
/// and no dependency outside the standard library. Distribution metadata is
/// read through `importlib.metadata`, then `pkg_resources`, then a `sys.path`
/// scan of `*.dist-info` directories so a Python 3.7 host still reports the
/// "installed but not importable" case that motivated this check.
const PROBE_SCRIPT: &str = r#"
import json
import os
import re
import sys

module_name = sys.argv[1] if len(sys.argv) > 1 else ""
dist_name = sys.argv[2] if len(sys.argv) > 2 else module_name

report = {
    "module": module_name,
    "distribution": dist_name,
    "python": sys.executable,
    "python_version": "%d.%d.%d" % (sys.version_info[0], sys.version_info[1], sys.version_info[2]),
    "imported": False,
    "dist_version": None,
    "dist_source": None,
    "module_version": None,
    "module_origin": None,
    "error_type": None,
    "error": None,
}


def _scan_dist_dirs(name):
    normalised = re.sub(r"[-_.]+", "_", name).strip("_").lower()
    if not normalised:
        return None, None
    prefix = normalised + "-"
    suffix = ".dist-info"
    legacy = normalised + ".egg-info"
    for entry_path in sys.path:
        try:
            names = os.listdir(entry_path)
        except Exception:
            continue
        for name in names:
            if name.startswith(prefix) and name.endswith(suffix):
                version = name[len(prefix):-len(suffix)]
                return (version or None), "dist_info_dir"
            if name == legacy:
                return None, "egg_info_dir"
    return None, None


def _dist_version(name):
    try:
        import importlib.metadata as metadata

        return metadata.version(name), "importlib.metadata"
    except Exception:
        pass
    try:
        import pkg_resources

        return pkg_resources.get_distribution(name).version, "pkg_resources"
    except Exception:
        pass
    return _scan_dist_dirs(name)


if dist_name:
    version, source = _dist_version(dist_name)
    report["dist_version"] = version
    report["dist_source"] = source

if module_name:
    try:
        module = __import__(module_name)
        report["imported"] = True
        origin = getattr(module, "__file__", None)
        report["module_origin"] = str(origin) if origin else None
        version = getattr(module, "__version__", None)
        report["module_version"] = str(version) if version is not None else None
    except Exception as exc:
        report["error_type"] = type(exc).__name__
        report["error"] = str(exc)

print(json.dumps(report))
"#;

#[cfg(test)]
mod tests;
