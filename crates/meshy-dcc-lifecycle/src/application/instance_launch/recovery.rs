//! Observe an incomplete launch. Only an adapter can decide how to stop its
//! instance. A process observation never grants permission to signal a PID.

use std::path::Path;
use std::time::{Duration, SystemTime};

use meshy_dcc_transport::discovery::types::ServiceEntry;
use serde_json::{Value, json};
use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

use super::{
    AMBIGUOUS_INSTANCE, HOST_RESTART_REQUIRED, HostProcess, HostRunState, LifecycleOperation,
    OPERATION_ID_ENV, OPERATION_METADATA_KEYS, PID_RECORD_SLACK_SECS, PROJECT_METADATA_KEYS,
    host_start, local_instance, open_lock_file, project_lock_path, running, started_by_record,
};
use crate::domain::refusal::{Refusal, RefusalKind};

#[derive(Debug, PartialEq)]
enum LaunchState {
    AwaitingRegistration,
    RestartRequired,
    Registered(uuid::Uuid),
    Exited { reason: Option<&'static str> },
    Unverified { reason: &'static str },
}

impl LaunchState {
    fn report(&self, operation: &LifecycleOperation) -> Value {
        let (state, reason, message) = match self {
            Self::AwaitingRegistration => (
                "awaiting_registration",
                None,
                "The launched app is running. Wait for registration or ask the user to save and close it in the app.",
            ),
            Self::RestartRequired => (
                "awaiting_registration",
                Some(HOST_RESTART_REQUIRED),
                "The app is open without its connector. Ask the user to save their work and restart it.",
            ),
            Self::Registered(_) => (
                "registered",
                None,
                "The app registered late. Check this instance for readiness. Only its connector can handle a safe stop.",
            ),
            Self::Exited { reason } => (
                "exited",
                *reason,
                "The launched process is gone. Check for an open app before considering another launch.",
            ),
            Self::Unverified { reason } => (
                "ownership_unverified",
                Some(*reason),
                "Core cannot verify the launch. Ask the user to save and close the app themselves.",
            ),
        };
        json!({
            "schema_version": 1,
            "operation_id": operation.operation_id,
            "state": state,
            "reason": reason,
            "pid": operation.pid,
            "instance_id": match self { Self::Registered(id) => Some(id), _ => None },
            "unsaved_work": "unknown",
            "can_close": false,
            "message": message,
        })
    }
}

/// A live observation of the original operation, separate from its saved result.
#[must_use]
pub fn launch_recovery(registry_dir: &Path, operation: &LifecycleOperation) -> Option<Value> {
    // Reuse can fill in the instance after a timeout or controller exit.
    // The original caller still needs the observation in both cases.
    let incomplete = operation.management.as_ref().is_some_and(|managed| {
        managed
            .result
            .as_ref()
            .is_none_or(|result| result.get("recovery").is_some())
    });
    (operation.launched && operation.owned && (operation.instance_id.is_none() || incomplete))
        .then(|| observe(registry_dir, operation).report(operation))
}

fn observe(registry_dir: &Path, operation: &LifecycleOperation) -> LaunchState {
    let Ok((entries, _)) = local_instance::snapshot_dcc_entries(registry_dir) else {
        return LaunchState::Unverified {
            reason: "registry_unreadable",
        };
    };
    observed_launch(&entries, operation, Some(registry_dir))
}

fn observed_launch(
    entries: &[ServiceEntry],
    operation: &LifecycleOperation,
    registry: Option<&Path>,
) -> LaunchState {
    let mut candidates = entries.iter().filter(|entry| {
        entry.host_pid == operation.pid
            || entry.pid == operation.pid
            || metadata(entry, OPERATION_METADATA_KEYS).any(|id| id == operation.operation_id)
    });
    let entry = candidates.next();
    let state = check_process(operation, registry.filter(|_| entry.is_none()));
    let Some(entry) = entry else {
        return state;
    };
    if state != LaunchState::AwaitingRegistration {
        return state;
    }
    if candidates.next().is_some() {
        return LaunchState::Unverified {
            reason: AMBIGUOUS_INSTANCE,
        };
    }
    if !matches_launch(entry, operation) {
        return LaunchState::Unverified {
            reason: "registration_conflict",
        };
    }
    LaunchState::Registered(entry.instance_id)
}

fn metadata<'a>(
    entry: &'a ServiceEntry,
    keys: &'static [&'static str],
) -> impl Iterator<Item = &'a str> {
    keys.iter().flat_map(move |key| {
        [
            entry.metadata.get(*key).map(String::as_str),
            entry.extras.get(*key).and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    })
}

/// A connector may launch the app itself or watch an app the user opened.
/// Only a direct child that inherited this launch marker belongs to the former.
fn matches_process(entry: &ServiceEntry, operation: &LifecycleOperation) -> bool {
    let Some(pid) = operation.pid.filter(|pid| *pid != 0) else {
        return false;
    };
    if entry.host_pid.or(entry.pid) == Some(pid) {
        return true;
    }
    let Some(host) = entry
        .host_pid
        .filter(|host| *host != 0 && entry.pid == Some(pid))
    else {
        return false;
    };
    let parent = Pid::from_u32(pid);
    let child = Pid::from_u32(host);
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[parent, child]),
        true,
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_exe(UpdateKind::Always)
            .with_environ(UpdateKind::Always),
    );
    let (Some(server), Some(app)) = (system.process(parent), system.process(child)) else {
        return false;
    };
    server.status() != ProcessStatus::Zombie
        && app.status() != ProcessStatus::Zombie
        && app.parent() == Some(parent)
        && app.start_time() >= server.start_time()
        && launch_marker(app, operation) == Some(true)
        && process_identity(server, operation) == LaunchState::AwaitingRegistration
}

/// Require affirmative and consistent host, project and operation evidence.
pub(super) fn matches_launch(entry: &ServiceEntry, operation: &LifecycleOperation) -> bool {
    let mut markers = metadata(entry, OPERATION_METADATA_KEYS).peekable();
    let mut projects = metadata(entry, PROJECT_METADATA_KEYS).peekable();
    let Ok(project) = operation.project.canonicalize() else {
        return false;
    };
    entry.dcc_type.eq_ignore_ascii_case(&operation.dcc_type)
        && markers.peek().is_some()
        && markers.all(|id| id == operation.operation_id)
        && project.is_dir()
        && projects.peek().is_some()
        && projects.all(|path| Path::new(path).canonicalize().is_ok_and(|p| p == project))
        && matches_process(entry, operation)
}

pub(super) fn verified_late_row(
    entries: &[ServiceEntry],
    operation: &LifecycleOperation,
    entry: &ServiceEntry,
) -> bool {
    operation.launched
        && operation.owned
        && operation.instance_id.is_none()
        && observed_launch(entries, operation, None) == LaunchState::Registered(entry.instance_id)
}

// Compare the marker here so no environment values leave the check.
fn launch_marker(process: &sysinfo::Process, operation: &LifecycleOperation) -> Option<bool> {
    (!process.environ().is_empty()).then(|| {
        let expected = format!("{OPERATION_ID_ENV}={}", operation.operation_id);
        process
            .environ()
            .iter()
            .any(|s| s.to_str() == Some(expected.as_str()))
    })
}

fn process_identity(process: &sysinfo::Process, operation: &LifecycleOperation) -> LaunchState {
    match_process(
        operation,
        process.start_time(),
        process.exe(),
        launch_marker(process, operation),
    )
}

fn check_process(operation: &LifecycleOperation, waiting: Option<&Path>) -> LaunchState {
    let Some(pid) = operation.pid.filter(|pid| *pid != 0) else {
        return LaunchState::Unverified {
            reason: "pid_not_recorded",
        };
    };
    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    let mut refresh = ProcessRefreshKind::nothing()
        .without_tasks()
        .with_exe(UpdateKind::Always)
        .with_environ(UpdateKind::Always);
    if waiting.is_some() {
        refresh = refresh.with_cmd(UpdateKind::Always);
    }
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, refresh);
    let Some(process) = system
        .process(pid)
        .filter(|p| p.status() != ProcessStatus::Zombie)
    else {
        return LaunchState::Exited { reason: None };
    };
    let state = process_identity(process, operation);
    if state == LaunchState::AwaitingRegistration
        && let Some(registry) = waiting
    {
        let host = HostProcess {
            pid: pid.as_u32(),
            executable: operation.executable.clone(),
            command: process
                .cmd()
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
            started_at: SystemTime::UNIX_EPOCH + Duration::from_secs(process.start_time()),
        };
        return registration_wait(registry, &operation.dcc_type, &host, SystemTime::now());
    }
    state
}

// The same restart advice as a projectless launch, but restricted to this
// process. An unrelated open window cannot explain this launch's timeout.
fn registration_wait(
    registry: &Path,
    dcc_type: &str,
    host: &HostProcess,
    now: SystemTime,
) -> LaunchState {
    if let Ok(plan) = host_start::host_plan(registry, dcc_type)
        && running::connects_when_opened_by_hand(&plan)
        && running::run_state(
            &running::open_hosts(&plan, std::slice::from_ref(host)),
            None,
            now,
        ) == HostRunState::RestartRequired
    {
        return LaunchState::RestartRequired;
    }
    LaunchState::AwaitingRegistration
}

fn match_process(
    operation: &LifecycleOperation,
    started: u64,
    executable: Option<&Path>,
    marker: Option<bool>,
) -> LaunchState {
    let unverified = |reason| LaunchState::Unverified { reason };
    let Some(recorded) = operation.pid_recorded_at_unix else {
        return unverified("pid_time_not_recorded");
    };
    if started == 0 {
        return unverified("start_time_unreadable");
    }
    if !started_by_record(started, recorded) {
        return LaunchState::Exited {
            reason: Some("pid_reused"),
        };
    }
    if started.saturating_add(PID_RECORD_SLACK_SECS) < operation.created_at_unix {
        return unverified("start_time_mismatch");
    }
    let Some(executable) = executable else {
        return unverified("executable_unreadable");
    };
    if !executable
        .canonicalize()
        .is_ok_and(|path| operation.executable.canonicalize().ok() == Some(path))
    {
        return unverified("executable_changed");
    }
    match marker {
        Some(true) => LaunchState::AwaitingRegistration,
        Some(false) => unverified("launch_marker_mismatch"),
        None => unverified("launch_marker_unreadable"),
    }
}

/// Even after a later start persists an instance ID, consent to discard must
/// still refer to the same, uniquely identified live process.
pub(super) fn verify_discard(
    registry: &Path,
    operation: &LifecycleOperation,
    entry: &ServiceEntry,
) -> anyhow::Result<()> {
    if observe(registry, operation) != LaunchState::Registered(entry.instance_id) {
        return Err(Refusal::new(
            RefusalKind::Conflict,
            "launch_ownership_unverified",
            "Cannot verify the original launch. Nothing was stopped. Ask the user to save and close the app.",
        ).into());
    }
    Ok(())
}

/// Resolve in memory. A read or failed stop must never turn a match into
/// permanent authority over a process. The stop path rechecks before dispatch.
pub(super) fn resolve_late(
    registry: &Path,
    operation: &LifecycleOperation,
) -> anyhow::Result<String> {
    let state = observe(registry, operation);
    if let LaunchState::Registered(id) = state {
        let path = project_lock_path(registry, &operation.dcc_type, &operation.project)?;
        let lock = open_lock_file(&path)?;
        // A controller can exit after recording the PID but before recording
        // the timeout. The project lock covers the entire live start.
        if lock.try_lock().is_err() {
            return Err(Refusal::new(
                RefusalKind::Unavailable,
                "launch_in_progress",
                "A start is still in progress. Nothing was stopped. Check the original operation.",
            )
            .into());
        }
        return Ok(id.to_string());
    }
    let reason = match state {
        LaunchState::AwaitingRegistration | LaunchState::RestartRequired => "unsaved_state_unknown",
        LaunchState::Unverified {
            reason: AMBIGUOUS_INSTANCE,
        } => AMBIGUOUS_INSTANCE,
        _ => "launch_ownership_unverified",
    };
    Err(Refusal::new(
        RefusalKind::Conflict,
        reason,
        "No verified connector for this launch. Nothing was stopped. Ask the user to save and close the app.",
    )
    .with_details(json!({ "recovery": state.report(operation) }))
    .into())
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
