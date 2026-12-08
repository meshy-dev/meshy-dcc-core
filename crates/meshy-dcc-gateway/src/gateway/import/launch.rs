//! Starting an installed host for an import: the lifecycle crate's start of
//! a host without a project, through the launch plan its install recorded.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use meshy_dcc_lifecycle::application::instance_launch::{StartHostRequest, start_host};

use super::host::HostError;
use super::jobs::LAUNCH_START_TIMEOUT;

/// Start the installed host `dcc_type` and wait until it is ready. Returns
/// the ID of the instance this start created.
pub(crate) async fn launch_host(
    registry_dir: &Path,
    dcc_type: &str,
) -> Result<Option<String>, HostError> {
    let report = start_host(StartHostRequest {
        dcc_type: dcc_type.to_string(),
        registry_dir: registry_dir.to_path_buf(),
        // Leave the job's own limit on the start the last word.
        timeout: LAUNCH_START_TIMEOUT.saturating_sub(Duration::from_secs(5)),
        interval: Duration::from_millis(500),
    })
    .await
    .map_err(|error| HostError::new("launch_failed", format!("{error:#}"), false))?;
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
    let code = if report.get("blocking_state").and_then(Value::as_str) == Some("timeout") {
        "launch_timeout"
    } else {
        "launch_failed"
    };
    Err(HostError::new(code, message, false))
}
