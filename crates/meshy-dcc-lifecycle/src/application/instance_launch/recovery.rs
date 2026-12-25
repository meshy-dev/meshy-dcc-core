//! Recovery of a launch whose host never registered.
//!
//! Such a launch leaves a running process and an owned record without an
//! instance, so there is no adapter to ask for a safe stop. The record names
//! the process, but a pid alone proves nothing: the process is the launched
//! host only while its start time, its executable and the operation ID in its
//! initial environment all match. Evidence that cannot be read counts as
//! missing, and a process that is not proven to be the host is never signalled.
//!
//! Core cannot tell whether an unregistered host holds unsaved work, so it is
//! closed only after the user agreed to lose it.

use std::path::Path;
use std::time::Duration;

use meshy_dcc_transport::discovery::service_identity::{
    ProcessVariable, RunningProcess, observe_running_process, system_time_to_unix_secs,
};
use meshy_dcc_transport::discovery::types::ServiceEntry;
use serde_json::{Value, json};

use super::{
    LifecycleStore, PID_RECORD_SLACK_SECS, claim_late_registration, has_contradictory_project,
    launched_by, open_lock_file, operation_summary, project_lock_path, running_launch_pid,
    same_path, started_by_record,
};
use crate::application::local_instance;
use crate::domain::refusal::{Refusal, RefusalKind};
use crate::domain::start_instance::{
    BlockingState, Invocation, LifecycleOperation, OPERATION_ID_ENV,
};

const RECOVERY_SCHEMA_VERSION: u8 = 1;
/// How long a closed host gets to exit before the outcome is reported.
const EXIT_WAIT: Duration = Duration::from_secs(10);

/// What became of an owned launch that recorded no instance.
#[derive(Debug, PartialEq)]
enum LaunchState {
    /// The launched host runs and has not registered.
    AwaitingRegistration,
    /// The host registered after its launch stopped waiting.
    Registered(Box<ServiceEntry>),
    /// The launched process is gone.
    Exited { reason: Option<&'static str> },
    /// It cannot be proven which process, or instance, the launch started.
    Unverified { reason: &'static str },
}

impl LaunchState {
    fn as_str(&self) -> &'static str {
        match self {
            Self::AwaitingRegistration => "awaiting_registration",
            Self::Registered(_) => "registered",
            Self::Exited { .. } => "exited",
            Self::Unverified { .. } => "ownership_unverified",
        }
    }

    fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Exited { reason } => *reason,
            Self::Unverified { reason } => Some(reason),
            _ => None,
        }
    }
}

fn is_unregistered_launch(operation: &LifecycleOperation) -> bool {
    operation.launched
        && operation.owned
        && operation
            .instance_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
}

/// The live recovery state of an owned launch without a registered instance,
/// or `None` for any other operation. Read-only.
#[must_use]
pub fn launch_recovery(registry_dir: &Path, operation: &LifecycleOperation) -> Option<Value> {
    is_unregistered_launch(operation)
        .then(|| recovery_value(registry_dir, operation, &Invocation::default()))
}

/// `invocation` repeats the caller's flags in the suggested start command.
pub(super) fn recovery_value(
    registry_dir: &Path,
    operation: &LifecycleOperation,
    invocation: &Invocation,
) -> Value {
    state_value(&observe(registry_dir, operation), operation, invocation)
}

fn observe(registry_dir: &Path, operation: &LifecycleOperation) -> LaunchState {
    match registered_launch(registry_dir, operation) {
        Ok(Some(entry)) => LaunchState::Registered(Box::new(entry)),
        Ok(None) => check_process(operation),
        Err(reason) => LaunchState::Unverified { reason },
    }
}

/// The one live row of the host `operation` launched. A row bound to another
/// project, or several rows, name no instance that could be acted on.
fn registered_launch(
    registry_dir: &Path,
    operation: &LifecycleOperation,
) -> Result<Option<ServiceEntry>, &'static str> {
    let entries = local_instance::select_entries(registry_dir, None, None)
        .map_err(|_| "registry_unreadable")?;
    let launch_pid = running_launch_pid(operation);
    let mut launched = entries
        .into_iter()
        .filter(|entry| launched_by(entry, operation, launch_pid));
    let Some(entry) = launched.next() else {
        return Ok(None);
    };
    if launched.next().is_some()
        || has_contradictory_project(&entry, &operation.project)
        || !entry.dcc_type.eq_ignore_ascii_case(&operation.dcc_type)
    {
        return Err("registration_conflict");
    }
    Ok(Some(entry))
}

/// Record a registration that arrived after the launch stopped waiting, so
/// the guarded stop can reach the instance.
pub(super) fn claim_registered_launch(
    registry_dir: &Path,
    store: &LifecycleStore,
    operation: &mut LifecycleOperation,
) -> anyhow::Result<()> {
    if operation.launched
        && operation.owned
        && operation.instance_id.is_none()
        && let Ok(Some(entry)) = registered_launch(registry_dir, operation)
    {
        claim_late_registration(store, &operation.operation_id, &entry)?;
        if let Some(claimed) = store.load(&operation.operation_id)? {
            *operation = claimed;
        }
    }
    Ok(())
}

fn check_process(operation: &LifecycleOperation) -> LaunchState {
    let Some(pid) = operation.pid else {
        return LaunchState::Unverified {
            reason: "pid_not_recorded",
        };
    };
    match observe_running_process(pid, OPERATION_ID_ENV) {
        Some(process) => match_process(operation, &process),
        None => LaunchState::Exited { reason: None },
    }
}

fn match_process(operation: &LifecycleOperation, process: &RunningProcess) -> LaunchState {
    let unverified = |reason| LaunchState::Unverified { reason };
    let Some(started) = process.started_at.and_then(system_time_to_unix_secs) else {
        return unverified("start_time_unreadable");
    };
    let recorded = operation
        .pid_recorded_at_unix
        .unwrap_or(operation.updated_at_unix);
    if !started_by_record(started, recorded) {
        return LaunchState::Exited {
            reason: Some("pid_reused"),
        };
    }
    if started.saturating_add(PID_RECORD_SLACK_SECS) < operation.created_at_unix {
        return unverified("start_time_mismatch");
    }
    match process.executable.as_deref() {
        None => return unverified("executable_unreadable"),
        Some(executable) if !same_path(executable, &operation.executable) => {
            return unverified("executable_changed");
        }
        Some(_) => {}
    }
    match &process.variable {
        ProcessVariable::Value(id) if *id == operation.operation_id => {
            LaunchState::AwaitingRegistration
        }
        ProcessVariable::Unreadable => unverified("launch_marker_unreadable"),
        _ => unverified("launch_marker_mismatch"),
    }
}

fn state_value(
    state: &LaunchState,
    operation: &LifecycleOperation,
    invocation: &Invocation,
) -> Value {
    let step = |id: &str, summary: &str, requires_consent: bool, command: Option<Value>| {
        let mut step = json!({
            "id": id, "summary": summary, "requires_consent": requires_consent,
        });
        if let Some(command) = command {
            step["command"] = command;
        }
        step
    };
    let start = || {
        let action = BlockingState::Timeout.next_action(
            &operation.dcc_type,
            Some(&operation.project),
            Some(&operation.operation_id),
            invocation,
        );
        Some(action["command"].clone())
    };
    let stop = |flags: &[&str]| {
        let mut command = vec![
            "meshy-dcc",
            "--non-interactive",
            "--output",
            "json",
            "stop-instance",
            "--operation-id",
            &operation.operation_id,
        ];
        command.extend(flags);
        Some(json!(command))
    };
    let close_in_app = || {
        step(
            "close_in_app",
            "Ask the user to save their work and close the app in its own window.",
            false,
            None,
        )
    };
    let (message, unsaved_work, next_steps) = match state {
        LaunchState::AwaitingRegistration => (
            "The app this operation launched is still running but its connector has not \
             registered. Core cannot see whether it holds unsaved work.",
            "unknown",
            vec![
                step(
                    "wait_for_registration",
                    "Start the same project again: Core waits for this app instead of launching \
                     a second one. Over MCP, use a new request_id.",
                    true,
                    start(),
                ),
                close_in_app(),
                step(
                    "close_discarding_unsaved",
                    "Close exactly this process. Unsaved work in it is lost, so run this only \
                     after the user agreed to that.",
                    true,
                    stop(&["--discard-unsaved"]),
                ),
            ],
        ),
        LaunchState::Registered(_) => (
            "The app registered after its launch stopped waiting.",
            "ask_instance",
            vec![
                step(
                    "use_registered_instance",
                    "Start the same project again to reuse this instance. Over MCP, use a new \
                     request_id.",
                    true,
                    start(),
                ),
                step(
                    "stop_registered_instance",
                    "Stop this instance through its connector, which refuses while work is unsaved.",
                    true,
                    stop(&[]),
                ),
            ],
        ),
        LaunchState::Exited { .. } => (
            "The process this operation launched is no longer running. If its window is still \
             open, the app continued in another process, which Core does not own.",
            "unknown",
            vec![step(
                "start_again",
                "Make sure the app is not still open, then start the project again. Over MCP, \
                 use a new request_id.",
                true,
                start(),
            )],
        ),
        LaunchState::Unverified { .. } => (
            "Core cannot prove which process this operation launched, so it will not close any.",
            "unknown",
            vec![close_in_app()],
        ),
    };
    json!({
        "schema_version": RECOVERY_SCHEMA_VERSION,
        "operation_id": operation.operation_id,
        "state": state.as_str(),
        "reason": state.reason(),
        "pid": operation.pid,
        "instance_id": match state {
            LaunchState::Registered(entry) => Some(entry.instance_id.to_string()),
            _ => None,
        },
        "can_close": *state == LaunchState::AwaitingRegistration,
        "unsaved_work": unsaved_work,
        "message": message,
        "next_steps": next_steps,
    })
}

/// Stop an owned launch that has no instance to ask for a safe stop.
///
/// `None` when `operation_id` is not such a launch, or its host registered
/// after all: the caller continues with the ordinary guarded stop. Otherwise
/// the report says whether the process exited; `ok` is false while it runs.
///
/// # Errors
///
/// A [`Refusal`] when nothing was stopped: the user did not agree to lose
/// unsaved work, the process is not proven to be the launched one, or a start
/// of the same project is still in progress.
pub async fn stop_unregistered_launch(
    registry_dir: &Path,
    operation_id: &str,
    dcc_type: Option<&str>,
    discard_unsaved: bool,
) -> anyhow::Result<Option<Value>> {
    let store = LifecycleStore::new(registry_dir);
    let Some(operation) = store.load(operation_id.trim())? else {
        return Ok(None);
    };
    if !is_unregistered_launch(&operation)
        || dcc_type.is_some_and(|dcc_type| !operation.dcc_type.eq_ignore_ascii_case(dcc_type))
    {
        return Ok(None);
    }

    // A start holds this lock until it ends, so the host is never closed under
    // a start that still waits for it, and no start adopts it meanwhile.
    let lock_path = project_lock_path(registry_dir, &operation.dcc_type, &operation.project)?;
    let lock = open_lock_file(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(Refusal::new(
                RefusalKind::Unavailable,
                "launch_in_progress",
                "a start of this project is still in progress; nothing was stopped. Retry when \
                 it has finished",
            )
            .into());
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }

    // That start may have registered the host by now.
    let Some(operation) = store.load(&operation.operation_id)? else {
        return Ok(None);
    };
    if !is_unregistered_launch(&operation) {
        return Ok(None);
    }
    let state = observe(registry_dir, &operation);
    let recovery = |state: &LaunchState| state_value(state, &operation, &Invocation::default());
    let refuse = |reason, message: &str, state: &LaunchState| {
        anyhow::Error::from(
            Refusal::new(RefusalKind::Conflict, reason, message)
                .with_details(json!({ "recovery": recovery(state) })),
        )
    };
    let report = |exited: bool, terminated: bool, state: &LaunchState| {
        json!({
            "ok": exited,
            "stopping": terminated && !exited,
            "exited": exited,
            "terminated": terminated,
            "dcc_type": operation.dcc_type,
            "instance_id": Value::Null,
            "operation": operation_summary(&operation),
            "stop_scope": "unregistered_launch",
            "recovery": recovery(state),
            "source": "local_start_instance",
        })
    };
    match &state {
        LaunchState::Registered(_) => return Ok(None),
        LaunchState::Exited { .. } => return Ok(Some(report(true, false, &state))),
        LaunchState::Unverified { .. } => {
            return Err(refuse(
                "launch_ownership_unverified",
                "Core cannot prove which process this operation launched; nothing was stopped. \
                 Ask the user to save and close the app",
                &state,
            ));
        }
        LaunchState::AwaitingRegistration if !discard_unsaved => {
            return Err(refuse(
                "unsaved_state_unknown",
                "the launched app never registered, so Core cannot tell whether work in it is \
                 unsaved; nothing was stopped. Ask the user to save and close it, or pass \
                 --discard-unsaved after they agreed to lose unsaved work",
                &state,
            ));
        }
        LaunchState::AwaitingRegistration => {}
    }

    // The process observed above may have exited since.
    match stop_if_launched(&operation)? {
        LaunchState::AwaitingRegistration => {}
        state @ LaunchState::Exited { .. } => return Ok(Some(report(true, false, &state))),
        state => {
            return Err(refuse(
                "launch_ownership_unverified",
                "the launched process changed while it was checked; nothing was stopped",
                &state,
            ));
        }
    }

    // The host may ignore the request. It is reported, never forced.
    let deadline = tokio::time::Instant::now() + EXIT_WAIT;
    loop {
        let state = check_process(&operation);
        let exited = matches!(state, LaunchState::Exited { .. });
        if exited || tokio::time::Instant::now() >= deadline {
            return Ok(Some(report(exited, true, &state)));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Ask the process of `operation` to end if it is still proven to be the
/// launched host, with nothing between that check and the signal. The process
/// was signalled only when this returns [`LaunchState::AwaitingRegistration`].
fn stop_if_launched(operation: &LifecycleOperation) -> anyhow::Result<LaunchState> {
    let _pinned = operation.pid.map(PinnedPid::open);
    let state = check_process(operation);
    if let (LaunchState::AwaitingRegistration, Some(pid)) = (&state, operation.pid) {
        meshy_dcc_gateway_ensure::stop_process(pid)?;
    }
    Ok(state)
}

/// Keeps a pid from being reused while it is checked and stopped. Windows
/// reuses an id once the last handle to its process closes; Unix has no such
/// handle here, and hands ids out in order, so it needs none.
struct PinnedPid {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl PinnedPid {
    #[cfg(windows)]
    fn open(pid: u32) -> Self {
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: plain FFI call; a null handle is checked in `drop`.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        Self { handle }
    }

    #[cfg(not(windows))]
    fn open(_pid: u32) -> Self {
        Self {}
    }
}

#[cfg(windows)]
impl Drop for PinnedPid {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: the handle was opened by `open` and is closed once.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
