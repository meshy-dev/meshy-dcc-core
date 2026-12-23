//! Starting an installed host for an import: the lifecycle crate's start of
//! a host without a project, through the launch plan its install recorded.

use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use meshy_dcc_lifecycle::application::instance_launch::{
    HostProcesses, StartHostRequest, start_host,
};
use meshy_dcc_lifecycle::domain::start_instance::BlockingState;

use super::host::HostError;
use super::jobs::LAUNCH_START_TIMEOUT;

/// The host is open, but its connector loads only when it is restarted.
pub const HOST_RESTART_REQUIRED: &str = "host_restart_required";

/// Start the installed host `dcc_type`, whose connector was installed at
/// `installed_at`, and wait until it is ready. Returns the ID of the instance
/// this start created, or of the copy among `processes` the user opened a
/// moment ago. An open copy without its connector is `host_restart_required`.
pub(crate) async fn launch_host(
    registry_dir: &Path,
    dcc_type: &str,
    installed_at: Option<SystemTime>,
    processes: HostProcesses,
) -> Result<Option<String>, HostError> {
    let report = start_host(StartHostRequest {
        dcc_type: dcc_type.to_string(),
        registry_dir: registry_dir.to_path_buf(),
        // Leave the job's own limit on the start the last word.
        timeout: LAUNCH_START_TIMEOUT.saturating_sub(Duration::from_secs(5)),
        interval: Duration::from_millis(500),
        installed_at,
        processes,
    })
    .await
    .map_err(|error| {
        HostError::new("launch_failed", format!("{error:#}"), false).because("launch_error")
    })?;
    if report.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(report
            .get("instance_id")
            .and_then(Value::as_str)
            .map(str::to_string));
    }
    let message = report
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("the host could not be started")
        .to_string();
    let blocking = report
        .get("blocking_state")
        .cloned()
        .and_then(|state| serde_json::from_value::<BlockingState>(state).ok());
    let error = match blocking {
        Some(BlockingState::Timeout) => {
            HostError::new("launch_timeout", message, false).because("launch_timeout")
        }
        Some(state @ BlockingState::RestartRequired) => {
            HostError::new(HOST_RESTART_REQUIRED, message, false).because(state.as_str())
        }
        Some(state @ BlockingState::AmbiguousReuse) => {
            HostError::new("ambiguous_instance", message, false).because(state.as_str())
        }
        // Why the start stopped, as the lifecycle names it.
        Some(state) if state != BlockingState::None => {
            HostError::new("launch_failed", message, false).because(state.as_str())
        }
        _ => HostError::new("launch_failed", message, false).because("launch_not_ready"),
    };
    Err(error)
}
