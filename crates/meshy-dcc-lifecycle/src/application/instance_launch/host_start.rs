//! Start a host whose connector is installed for the user rather than into
//! a project (Blender, Maya, Houdini, ...), with no project.
//!
//! The launch plan comes only from the registry, where `meshy-dcc install`
//! recorded it; a plan that names a project or project markers belongs to a
//! per-project host and is refused. The started instance is recognized only
//! by this launch's operation ID or process ID: another instance of the same
//! host that registers meanwhile is never taken for it.
//!
//! The DCC type matches however it is spelled (`substance3d-painter`,
//! `substance3d_painter`): the plan, the lock and the started instance are
//! all found by its normalized key.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::application::local_control;
use crate::application::local_instance;
use crate::domain::rest::WaitReadyRequest;
use crate::domain::start_instance::{
    BlockingState, LaunchPlan, LaunchPlanDocument, LaunchPlanError, LaunchPlanSource,
    OPERATION_METADATA_KEYS, PLACEHOLDER_PROJECT,
};

use super::plan::{StatePlan, normalized_dcc_key, state_plan};
use super::{entry_metadata, spawn_host};

/// A request to start the host of `dcc_type` without a project.
#[derive(Debug, Clone)]
pub struct StartHostRequest {
    pub dcc_type: String,
    pub registry_dir: PathBuf,
    /// Start, registration and readiness together.
    pub timeout: Duration,
    pub interval: Duration,
}

/// Start the host of `request.dcc_type` and wait until the instance it
/// started is ready. The report has `ok`, `blocking_state`, `message`, and on
/// success `instance_id`; `pid` once a process was started.
///
/// # Errors
///
/// Only unexpected I/O failures; expected failures are reports with
/// `ok: false`.
pub async fn start_host(request: StartHostRequest) -> anyhow::Result<Value> {
    let started = Instant::now();
    let dcc_type = request.dcc_type.trim().to_ascii_lowercase();
    let operation_id = uuid::Uuid::new_v4().to_string();
    let failure = |blocking: BlockingState, message: String, extra: Value| {
        let mut report = json!({
            "ok": false,
            "operation_id": operation_id,
            "dcc_type": dcc_type,
            "blocking_state": blocking.as_str(),
            "message": message,
            "instance_id": Value::Null,
        });
        if let (Some(report), Some(extra)) = (report.as_object_mut(), extra.as_object()) {
            report.extend(extra.clone());
        }
        Ok(report)
    };

    let lock =
        tokio::time::timeout(request.timeout, host_lock(&request.registry_dir, &dcc_type)).await;
    let Ok(lock) = lock else {
        return failure(
            BlockingState::Timeout,
            format!("another start of {dcc_type} held it past the deadline"),
            json!({}),
        );
    };
    let _lock = lock?;
    // Starting a host past the deadline would start one nobody waits for.
    if started.elapsed() >= request.timeout {
        return failure(
            BlockingState::Timeout,
            format!("the deadline passed before {dcc_type} could be started"),
            json!({}),
        );
    }

    let plan = match host_plan(&request.registry_dir, &dcc_type) {
        Ok(plan) => plan,
        Err((blocking, message)) => return failure(blocking, message, json!({})),
    };

    // The host is told the type as its install recorded it in the plan.
    let plan_dcc = plan.dcc_type.trim().to_ascii_lowercase();
    let child = match spawn_host(&plan, &plan_dcc, None, &operation_id, &request.registry_dir) {
        Ok(child) => child,
        Err(error) => {
            return failure(
                BlockingState::LaunchFailed,
                format!("starting {dcc_type} failed: {error}"),
                json!({}),
            );
        }
    };
    let pid = child.id();
    drop(child);

    let interval = request.interval.max(Duration::from_millis(50));
    let key = normalized_dcc_key(&dcc_type);
    let entry = loop {
        let entries = local_instance::select_entries(&request.registry_dir, None, None)?;
        if let Some(entry) = entries.into_iter().find(|entry| {
            normalized_dcc_key(&entry.dcc_type) == key
                && (entry_metadata(entry, OPERATION_METADATA_KEYS) == Some(operation_id.as_str())
                    || entry.pid == Some(pid)
                    || entry.host_pid == Some(pid))
        }) {
            break entry;
        }
        if started.elapsed() >= request.timeout {
            return failure(
                BlockingState::Timeout,
                format!(
                    "{dcc_type} was started (pid {pid}) but did not register within {:?}",
                    request.timeout
                ),
                json!({ "pid": pid }),
            );
        }
        tokio::time::sleep(interval).await;
    };
    let instance_id = entry.instance_id.to_string();

    let readiness = local_control::wait_ready_local(
        request.registry_dir.clone(),
        WaitReadyRequest {
            // The type as the instance registered it.
            dcc_type: Some(entry.dcc_type.clone()),
            instance_id: Some(instance_id.clone()),
            required: Vec::new(),
            timeout: request.timeout.saturating_sub(started.elapsed()),
            interval,
        },
    )
    .await?;
    if readiness.get("ready").and_then(Value::as_bool) != Some(true) {
        return failure(
            BlockingState::Timeout,
            format!(
                "{dcc_type} registered but was not ready within {:?}",
                request.timeout
            ),
            json!({ "pid": pid, "instance_id": instance_id }),
        );
    }
    Ok(json!({
        "ok": true,
        "operation_id": operation_id,
        "dcc_type": dcc_type,
        "blocking_state": BlockingState::None.as_str(),
        "instance_id": instance_id,
        "pid": pid,
    }))
}

/// Whether the registry (or the read-only `transition` registry) holds a
/// launch plan that starts the host of `dcc_type` without a project: the
/// plan [`start_host`] would use.
#[must_use]
pub fn can_start_host(registry_dir: &Path, transition: Option<&Path>, dcc_type: &str) -> bool {
    host_plan_in(registry_dir, transition, dcc_type).is_ok()
}

/// The registry's launch plan for `dcc_type`, when it starts the host
/// without a project.
fn host_plan(registry_dir: &Path, dcc_type: &str) -> Result<LaunchPlan, (BlockingState, String)> {
    let transition = meshy_dcc_paths::transition_registry_dir(registry_dir);
    host_plan_in(registry_dir, transition.as_deref(), dcc_type)
}

fn host_plan_in(
    registry_dir: &Path,
    transition: Option<&Path>,
    dcc_type: &str,
) -> Result<LaunchPlan, (BlockingState, String)> {
    let (raw, path) = match state_plan(registry_dir, transition, dcc_type) {
        None => {
            return Err((
                BlockingState::LaunchPlanMissing,
                format!("no launch plan is recorded for {dcc_type}; install its connector again"),
            ));
        }
        Some(StatePlan::Own(path)) => match std::fs::read_to_string(&path) {
            Ok(raw) => (raw, path),
            Err(_) => return Err(invalid(LaunchPlanError::UnreadablePlan(path))),
        },
        Some(StatePlan::Transition { path, raw }) => (raw, path),
        Some(StatePlan::TransitionUnreadable(path)) => {
            return Err(invalid(LaunchPlanError::UnreadablePlan(path)));
        }
    };
    let document: LaunchPlanDocument = serde_json::from_str(&raw)
        .map_err(|error| invalid(LaunchPlanError::MalformedPlan(error.to_string())))?;
    let needs_project = document
        .project_markers
        .iter()
        .any(|marker| !marker.trim().is_empty())
        || document
            .argv
            .iter()
            .any(|token| token.contains(PLACEHOLDER_PROJECT));
    if needs_project {
        return Err((
            BlockingState::InvalidLaunchPlan,
            format!("{dcc_type} starts with a project; open its project instead"),
        ));
    }
    // The plan file is named by the normalized key, so the plan of this host
    // may spell its type another way; it is checked against its own spelling
    // then, which `{dcc_type}` and the host's environment both get. A plan
    // that declares another host is still refused.
    let spelling = if normalized_dcc_key(&document.dcc_type) == normalized_dcc_key(dcc_type) {
        document.dcc_type.trim().to_ascii_lowercase()
    } else {
        dcc_type.to_string()
    };
    // No `{project}` token remains, so the project argument is never used.
    LaunchPlan::from_document(
        document,
        &spelling,
        Path::new(""),
        None,
        LaunchPlanSource::StateRegistry,
        Some(path),
    )
    .map_err(invalid)
}

fn invalid(error: LaunchPlanError) -> (BlockingState, String) {
    (error.blocking_state(), error.message())
}

/// One start of a host at a time, however its type is spelled.
async fn host_lock(registry_dir: &Path, dcc_type: &str) -> anyhow::Result<std::fs::File> {
    use sha2::{Digest, Sha256};
    let key = format!("{}|host", normalized_dcc_key(dcc_type));
    let path = registry_dir.join("start-instance/locks").join(format!(
        "{}.lock",
        Sha256::digest(key.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    ));
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        file.lock()?;
        Ok::<_, std::io::Error>(file)
    })
    .await?
    .map_err(Into::into)
}
