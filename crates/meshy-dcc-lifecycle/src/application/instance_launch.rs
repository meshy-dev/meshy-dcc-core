//! Project-bound DCC launch and wait-ready workflow.
//!
//! `meshy-dcc start-instance` closes the zero-instance gap: with no live
//! instance for a DCC type it launches the recorded host bound to an exact
//! project, waits for registry registration, and — with `--wait-ready` — waits
//! for terminal readiness before returning a deterministic instance selection.
//!
//! Contract boundaries enforced here:
//!
//! * launching a GUI process requires explicit operator authorization;
//! * nothing is downloaded, installed, upgraded, or reconfigured;
//! * process creation is never reported as readiness;
//! * one operation ID spans launch, registration, bootstrap, and readiness;
//! * an instance bound to another project is reported, never reused;
//! * a second identical request converges instead of launching a second host,
//!   also while the first host is still starting and has not registered;
//! * an instance that accepted a stop is waited out, never reused.

use anyhow::Context;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use meshy_dcc_transport::discovery::service_identity::{
    running_process_started_at, system_time_to_unix_secs,
};
use meshy_dcc_transport::discovery::types::ServiceEntry;
use serde_json::{Value, json};

use crate::application::local_control;
use crate::application::local_instance;
use crate::domain::rest::WaitReadyRequest;
use crate::domain::start_instance::{
    AMBIGUOUS_INSTANCE, BlockingState, CATEGORY_OUTCOME_UNKNOWN, DCC_TYPE_ENV,
    HOST_RESTART_REQUIRED, Invocation, LIFECYCLE_OPERATION_SCHEMA_VERSION, LaunchPlan, LaunchStage,
    LifecycleOperation, OPERATION_ID_ENV, OPERATION_METADATA_KEYS, PROJECT_ENV,
    PROJECT_METADATA_KEYS, ProjectPathError, START_INSTANCE_REPORT_SCHEMA_VERSION,
    StartInstanceRequest, check_project_dir, classify_blocking_state, wait_for_instance,
};

mod host_start;
mod ownership;
pub mod plan;
mod recovery;
mod running;
mod store;

pub use host_start::{StartHostRequest, can_start_host, start_host};
pub use ownership::project_list_launch_ownership;
pub use plan::{PlanResolution, missing_project_marker};
pub use recovery::launch_recovery;
pub use running::{HostProcess, HostProcesses, HostRunState, host_run_state};
pub use store::LifecycleStore;
use store::binding_key;

/// Readiness/host-progress metadata keys surfaced verbatim in diagnostics. Core
/// does not interpret them; the adapter owns their meaning.
const HOST_PROGRESS_METADATA_KEYS: &[&str] = &[
    "compiling",
    "importing",
    "refreshing",
    "updating",
    "play_mode",
    "domain_reload",
    "progress_stage",
    "progress_phase",
    "progress_message",
];
/// Metadata keys that may carry a native window handle when the adapter has one.
const WINDOW_HANDLE_METADATA_KEYS: &[&str] = &[
    "window_handle",
    "native_window_handle",
    "hwnd",
    "meshy_dcc_window_handle",
    "meshy_dcc.window_handle",
];

/// Run one project-bound start-and-wait operation and return its terminal report.
///
/// Expected failures (missing plan, authorization, timeout, ambiguity) return a
/// structured report with `ok: false` instead of an error, so callers keep a
/// machine-readable next action. Only unexpected I/O failures propagate as
/// `Err`.
pub async fn start_instance(request: StartInstanceRequest) -> anyhow::Result<Value> {
    start_instance_with_id(request, uuid::Uuid::new_v4().to_string()).await
}

/// The shared CLI/MCP launch path. An admitted MCP request retains its original
/// operation record and caller context while registration/readiness proceeds.
pub async fn start_instance_with_id(
    request: StartInstanceRequest,
    operation_id: String,
) -> anyhow::Result<Value> {
    let mut request = request;
    let queued_at = Instant::now();
    let mut project = check_project_dir(&request.project);
    let _lock = if request.authorized
        && !request.dry_run
        && let Ok(canonical) = &project
    {
        let lock = tokio::time::timeout(
            request.timeout,
            project_lock(&request.registry_dir, &request.dcc_type, canonical),
        )
        .await
        .context("launch deadline elapsed before project lock")??;
        // The folder may have disappeared or the link changed while queued.
        // Never dispatch against a different project under this lock.
        project = match check_project_dir(&request.project) {
            Ok(current) if current != *canonical => Err(ProjectPathError::Inaccessible),
            checked => checked,
        };
        Some(lock)
    } else {
        None
    };
    request.timeout = request.timeout.saturating_sub(queued_at.elapsed());
    anyhow::ensure!(
        !request.timeout.is_zero(),
        "launch deadline elapsed before dispatch"
    );
    run_start_instance(request, operation_id, project).await
}

pub async fn project_lock(
    registry_dir: &Path,
    dcc_type: &str,
    project: &Path,
) -> anyhow::Result<std::fs::File> {
    let path = project_lock_path(registry_dir, dcc_type, project)?;
    tokio::task::spawn_blocking(move || {
        let file = open_lock_file(&path)?;
        file.lock()?;
        Ok::<_, std::io::Error>(file)
    })
    .await?
    .map_err(Into::into)
}

fn project_lock_path(
    registry_dir: &Path,
    dcc_type: &str,
    project: &Path,
) -> anyhow::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    // Same DCC type, however it is spelled, must share one lock.
    let key = format!(
        "{}|{}",
        dcc_type.trim().to_ascii_lowercase(),
        project.canonicalize()?.display()
    );
    Ok(registry_dir.join("start-instance/locks").join(format!(
        "{}.lock",
        Sha256::digest(key.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )))
}

fn open_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

async fn run_start_instance(
    request: StartInstanceRequest,
    operation_id: String,
    project: Result<PathBuf, ProjectPathError>,
) -> anyhow::Result<Value> {
    let started = Instant::now();
    let dcc_type = request.dcc_type.trim().to_ascii_lowercase();
    let requested_project = request.project.clone();
    let store = LifecycleStore::new(&request.registry_dir);
    let report = ReportContext {
        dcc_type: &dcc_type,
        requested_project: &requested_project,
        project: None,
        operation_id: &operation_id,
        registry_dir: &request.registry_dir,
        store: &store,
        started,
        dry_run: request.dry_run,
        authorized: request.authorized,
        invocation: &request.invocation,
    };

    // ── Stage: project binding ──────────────────────────────────────────────
    let project = match project {
        Ok(project) => readable_path(&project),
        Err(error) => return Ok(report.rejected_project(error)),
    };
    let report = report.with_project(&project);

    // ── Stage: resolve the adapter launch plan ──────────────────────────────
    let plan = match plan::resolve(&request, &project) {
        PlanResolution::Resolved(plan) => plan,
        PlanResolution::Missing => {
            let searched = plan::candidate_paths(&request, &project);
            return Ok(report.failure(
                LaunchStage::ResolvePlan,
                BlockingState::LaunchPlanMissing,
                format!(
                    "no launch plan published for '{dcc_type}' and project {}; searched {}",
                    project.display(),
                    searched
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                json!({ "searched": searched }),
            ));
        }
        PlanResolution::Invalid { plan_path, error } => {
            return Ok(report.failure(
                LaunchStage::ResolvePlan,
                error.blocking_state(),
                error.message(),
                json!({ "launch_plan_path": plan_path }),
            ));
        }
    };

    if let Some(marker) = missing_project_marker(&plan, &project) {
        return Ok(report.failure(
            LaunchStage::ProjectBinding,
            BlockingState::ProjectMarkerMissing,
            format!(
                "project {} is missing the adapter binding marker '{marker}'",
                project.display()
            ),
            json!({ "missing_marker": marker }),
        ));
    }

    let mut operation = store.load(&operation_id)?.unwrap_or_else(|| {
        LifecycleOperation::new(
            &operation_id,
            &dcc_type,
            &project,
            &plan.executable,
            plan.version.clone(),
        )
    });
    operation.executable = plan.executable.clone();
    operation.version = plan.version.clone();

    // ── Stage: dry run ──────────────────────────────────────────────────────
    if request.dry_run {
        return Ok(report.dry_run(&plan));
    }

    // ── Stage: authorization ────────────────────────────────────────────────
    if !request.authorized {
        return Ok(report.failure(
            LaunchStage::Authorization,
            BlockingState::AuthorizationRequired,
            format!(
                "launching {}{} requires explicit operator authorization; re-run with --yes",
                plan.executable.display(),
                plan.version
                    .as_deref()
                    .map(|version| format!(" ({version})"))
                    .unwrap_or_default()
            ),
            json!({ "launch_plan": plan.summary() }),
        ));
    }

    // ── Stage: reuse / convergence ──────────────────────────────────────────
    // An instance that accepted a stop still looks live until its host exits;
    // wait that out, then launch a fresh host instead of adopting it. A host
    // an earlier launch started but that has not registered yet is waited for
    // too, instead of spawning a second one.
    let reuse = loop {
        let reuse = find_reusable(
            &request.registry_dir,
            &dcc_type,
            &project,
            &store,
            request.instance_id.as_deref(),
        )?;
        if !matches!(reuse, Reuse::Stopping(_) | Reuse::PendingOwner(_))
            || started.elapsed() >= request.timeout
        {
            break reuse;
        }
        tokio::time::sleep(request.interval.max(Duration::from_millis(50))).await;
    };
    let (entry, reused, attempts, converged, bind_owner) = match reuse {
        Reuse::Stopping(stopping) => {
            return Ok(report.failure(
                LaunchStage::Reuse,
                BlockingState::Timeout,
                format!(
                    "{dcc_type} instance {} accepted a stop but has not exited within {:?}; \
                     wait for it to close, or ask the user to close it",
                    stopping.join(", "),
                    request.timeout
                ),
                json!({ "stopping": stopping, "launch_plan": plan.summary() }),
            ));
        }
        Reuse::Ambiguous(candidates) => {
            return Ok(report.failure(
                LaunchStage::Reuse,
                BlockingState::AmbiguousReuse,
                format!(
                    "several live {dcc_type} instances claim project {}; refusing to choose",
                    project.display()
                ),
                json!({ "candidates": candidates, "launch_plan": plan.summary() }),
            ));
        }
        Reuse::PendingOwner(pending) => {
            let mut value = report.failure(
                LaunchStage::Reuse,
                BlockingState::AdapterBootstrap,
                format!(
                    "{dcc_type} launched by operation {} (pid {}) is still running but has not \
                     registered within {:?}; refusing to spawn a second host. Wait for it to \
                     finish starting, or ask the user to close it",
                    pending.operation_id,
                    pending.pid.unwrap_or_default(),
                    request.timeout
                ),
                json!({
                    "pending_operation": operation_summary(&pending),
                    "launch_plan": plan.summary(),
                }),
            );
            value["recovery"] = json!(launch_recovery(&request.registry_dir, &pending));
            value["converged_on_operation_id"] = Value::String(pending.operation_id);
            mark_outcome_unknown(&mut value);
            value["next_action"] =
                BlockingState::Timeout.next_action(&dcc_type, None, None, &request.invocation);
            return Ok(value);
        }
        Reuse::Instance {
            entry,
            owning_operation,
            launched_by_owner,
        } => {
            // Repeated observations can converge on the same unowned row.
            // Only a verified launch can lend ownership to a later request.
            let bind_owner = owning_operation.is_none();
            let owner = owning_operation.filter(|owner| {
                launched_by_owner
                    && match &owner.instance_id {
                        Some(id) => {
                            *id == entry.instance_id.to_string()
                                && (!owner.owned || recovery::matches_launch(&entry, owner))
                        }
                        None => local_instance::snapshot_dcc_entries(&request.registry_dir)
                            .is_ok_and(|(live, _)| {
                                recovery::verified_late_row(&live, owner, &entry)
                            }),
                    }
            });
            let converged = owner
                .as_ref()
                .map(|owner| owner.operation_id.clone())
                .filter(|id| id != &operation_id);
            operation.launched = false;
            operation.owned = owner.as_ref().is_some_and(|owner| {
                owner.owned
                    && match (&operation.management, &owner.management) {
                        (Some(caller), Some(original)) => caller.owner == original.owner,
                        (Some(_), None) => false,
                        (None, _) => true,
                    }
            });
            operation.record_pid(entry.pid.or(entry.host_pid));
            if let Some(owner) = owner.filter(|owner| owner.operation_id != operation_id) {
                claim_late_registration(&store, &owner.operation_id, &entry)?;
            }
            (entry, true, 1, Some(converged), bind_owner)
        }
        Reuse::None => {
            // ── Stage: launch ───────────────────────────────────────────────
            anyhow::ensure!(
                started.elapsed() < request.timeout,
                "launch deadline elapsed before host dispatch"
            );
            let child = match spawn_host(
                &plan,
                &dcc_type,
                Some(&project),
                &operation_id,
                &request.registry_dir,
            ) {
                Ok(child) => child,
                Err(error) => {
                    return Ok(report.failure(
                        LaunchStage::Launch,
                        BlockingState::LaunchFailed,
                        format!("spawning {} failed: {error}", plan.executable.display()),
                        json!({
                            "launch_plan": plan.summary(),
                            "os_error": error.to_string(),
                        }),
                    ));
                }
            };
            let pid = child.id();
            drop(child);

            operation.launched = true;
            operation.owned = true;
            operation.record_pid(Some(pid));
            operation.touch();
            store.save(&operation)?;

            // ── Stage: registration ─────────────────────────────────────────
            let registration = wait_for_registration(
                &request.registry_dir,
                &dcc_type,
                &project,
                &operation_id,
                Some(pid),
                request.timeout.saturating_sub(started.elapsed()),
                request.interval,
            )
            .await?;

            let Some(entry) = registration.entry else {
                operation.blocking_state = Some(BlockingState::Timeout.as_str().to_string());
                operation.touch();
                store.save(&operation)?;
                let mut value = report.failure(
                    LaunchStage::Registration,
                    BlockingState::Timeout,
                    format!(
                        "{dcc_type} was launched (pid {pid}) but did not register within {:?}",
                        request.timeout
                    ),
                    json!({
                        "launch_plan": plan.summary(),
                        "pid": pid,
                        "attempts": registration.attempts,
                        "unbound_instances": registration.unbound_instances,
                        "other_project_instances": registration.other_project_instances,
                    }),
                );
                // A PID is a diagnostic, never a stop target.
                value["pid"] = Value::from(pid);
                value["launched"] = Value::Bool(true);
                value["owned"] = Value::Bool(true);
                value["recovery"] = json!(launch_recovery(&request.registry_dir, &operation));
                mark_outcome_unknown(&mut value);
                return Ok(value);
            };
            (entry, false, registration.attempts, None, true)
        }
    };
    let persist = |operation: &LifecycleOperation| {
        if bind_owner {
            store.save(operation)
        } else {
            store.save_unbound(operation)
        }
    };

    operation.instance_id = Some(entry.instance_id.to_string());
    operation.touch();
    persist(&operation)?;

    // ── Stage: readiness ────────────────────────────────────────────────────
    let mut readiness = None;
    if request.wait_ready {
        let remaining = request.timeout.saturating_sub(started.elapsed());
        readiness = Some(
            local_control::wait_ready_local(
                request.registry_dir.clone(),
                WaitReadyRequest {
                    dcc_type: Some(dcc_type.clone()),
                    instance_id: Some(entry.instance_id.to_string()),
                    required: request.required.clone(),
                    timeout: remaining,
                    interval: request.interval,
                },
            )
            .await?,
        );
    }

    let ready = match readiness.as_ref() {
        Some(readiness) => readiness
            .get("ready")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        None => true,
    };
    let blocking = if !ready {
        match classify_blocking_state(&entry.metadata) {
            BlockingState::None => BlockingState::Timeout,
            classified => classified,
        }
    } else if request.wait_ready {
        BlockingState::None
    } else {
        classify_blocking_state(&entry.metadata)
    };
    // Without `--wait-ready` the operation still must not claim readiness it
    // has not observed: registration alone is not adapter readiness.
    let ready = if request.wait_ready {
        ready
    } else {
        ready && blocking == BlockingState::None && local_instance::direct_control_ready(&entry)
    };

    operation.blocking_state = Some(blocking.as_str().to_string());
    operation.touch();
    persist(&operation)?;

    let mut value = report.terminal(
        &entry,
        reused,
        ready,
        &plan,
        &operation,
        attempts,
        readiness.as_ref(),
    );
    if let Some(converged) = converged {
        value["converged_on_operation_id"] = converged.map(Value::String).unwrap_or(Value::Null);
    }
    report.set_blocking_state(&mut value, blocking);
    if blocking == BlockingState::Timeout {
        value["message"] = Value::String(format!(
            "{dcc_type} instance {} registered but was not ready within {:?}",
            local_instance::instance_short(&entry),
            request.timeout
        ));
        mark_outcome_unknown(&mut value);
        value["next_action"] =
            wait_for_instance(&dcc_type, &entry.instance_id.to_string(), &request.required);
    }
    Ok(value)
}

/// Resolve the operation an operator wants to stop, guarded by lifecycle
/// ownership. Returns the stored operation when `operation_id` is supplied.
pub fn resolve_owned_operation(
    registry_dir: &Path,
    dcc_type: Option<&str>,
    instance_id: Option<&str>,
    operation_id: Option<&str>,
) -> anyhow::Result<Option<LifecycleOperation>> {
    let Some(operation_id) = operation_id.map(str::trim) else {
        return Ok(None);
    };
    anyhow::ensure!(
        !operation_id.is_empty()
            && operation_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
        "invalid launch operation ID; nothing was stopped"
    );
    let store = LifecycleStore::new(registry_dir);
    let Some(mut operation) = store.load(operation_id)? else {
        anyhow::bail!("no lifecycle operation '{operation_id}' is recorded locally");
    };
    if operation.operation_id != operation_id || !operation.launched || !operation.owned {
        anyhow::bail!(
            "operation '{operation_id}' did not launch its own process; refusing to stop an instance it does not own"
        );
    }
    if let Some(dcc_type) = dcc_type
        && !operation.dcc_type.eq_ignore_ascii_case(dcc_type)
    {
        anyhow::bail!(
            "operation '{operation_id}' owns a {} instance, not '{dcc_type}'",
            operation.dcc_type
        );
    }
    if operation.instance_id.is_none() {
        operation.instance_id = Some(recovery::resolve_late(registry_dir, &operation)?);
    } else {
        anyhow::ensure!(
            operation
                .instance_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty()),
            "empty registered instance ID; nothing was stopped"
        );
        follow_reregistered_instance(registry_dir, &store, &mut operation)?;
    }
    if let Some(instance_id) = instance_id
        && operation.instance_id.as_deref() != Some(instance_id)
        && !instance_matches_operation(instance_id, &operation)
    {
        anyhow::bail!(
            "operation '{operation_id}' does not own instance '{instance_id}' (owned: {:?})",
            operation.instance_id
        );
    }
    Ok(Some(operation))
}

/// Match the actual callback target after any wait for hook publication.
pub(crate) fn verify_stop_target(
    registry: &Path,
    operation: &LifecycleOperation,
    entry: &ServiceEntry,
    discard_unsaved: bool,
) -> anyhow::Result<()> {
    let current = LifecycleStore::new(registry)
        .load(&operation.operation_id)?
        .context("launch operation disappeared; nothing was stopped")?;
    let id = entry.instance_id.to_string();
    anyhow::ensure!(
        current.operation_id == operation.operation_id
            && current.launched
            && current.owned
            && current.pid == operation.pid
            && operation.instance_id.as_deref() == Some(&id)
            && running_launch_pid(&current).is_some()
            && recovery::matches_launch(entry, &current),
        "live instance no longer matches the original launch PID, operation and project; nothing was stopped"
    );
    let current_id = match &current.instance_id {
        Some(id) => {
            if discard_unsaved {
                recovery::verify_discard(registry, &current, entry)?;
            }
            id.clone()
        }
        None => recovery::resolve_late(registry, &current)?,
    };
    anyhow::ensure!(
        current_id == id,
        "launch target changed; nothing was stopped"
    );
    Ok(())
}

/// A launched host can register again under a new instance id (its server
/// restarted in place) while its row still carries the operation id it was
/// launched with. Follow that one row instead of losing the instance.
fn follow_reregistered_instance(
    registry_dir: &Path,
    store: &LifecycleStore,
    operation: &mut LifecycleOperation,
) -> anyhow::Result<()> {
    let entries = local_instance::select_entries(registry_dir, Some(&operation.dcc_type), None)?;
    let recorded = operation.instance_id.as_deref().unwrap_or_default();
    if entries
        .iter()
        .any(|entry| entry.instance_id.to_string() == recorded)
    {
        return Ok(());
    }
    let bound: Vec<&ServiceEntry> = entries
        .iter()
        .filter(|entry| {
            entry_metadata(entry, OPERATION_METADATA_KEYS) == Some(operation.operation_id.as_str())
        })
        .collect();
    if let [entry] = bound.as_slice()
        && running_launch_pid(operation).is_some()
        && recovery::matches_launch(entry, operation)
    {
        let instance_id = entry.instance_id.to_string();
        if store.modify(&operation.operation_id, |stored| {
            if stored.instance_id != operation.instance_id
                || !recovery::matches_launch(entry, stored)
            {
                return Ok(false);
            }
            stored.instance_id = Some(instance_id.clone());
            Ok(true)
        })? {
            operation.instance_id = Some(instance_id);
        }
    }
    Ok(())
}

fn instance_matches_operation(instance_id: &str, operation: &LifecycleOperation) -> bool {
    let Some(owned) = operation.instance_id.as_deref() else {
        return false;
    };
    let instance_id = instance_id.to_ascii_lowercase();
    let owned = owned.to_ascii_lowercase();
    instance_id.len() >= 4 && owned.starts_with(&instance_id)
}

/// Owned-operation lookup used when the caller only knows dcc_type + project.
pub fn owned_operation_for(
    registry_dir: &Path,
    dcc_type: &str,
    project: &Path,
) -> anyhow::Result<Option<LifecycleOperation>> {
    LifecycleStore::new(registry_dir).find_owned(dcc_type, project)
}

// ── Reuse / convergence ────────────────────────────────────────────────────

#[allow(clippy::large_enum_variant)]
enum Reuse {
    None,
    /// An owned launch whose host is still running but has not registered.
    PendingOwner(LifecycleOperation),
    Instance {
        entry: ServiceEntry,
        owning_operation: Option<LifecycleOperation>,
        /// `owning_operation` launched the process behind `entry`.
        launched_by_owner: bool,
    },
    Ambiguous(Vec<String>),
    /// Project instances that accepted a stop and have not exited yet.
    Stopping(Vec<String>),
}

/// `instance_hint` is the caller's `--instance-id`: it narrows convergence to
/// one exact instance instead of letting several project matches stay
/// ambiguous.
fn find_reusable(
    registry_dir: &Path,
    dcc_type: &str,
    project: &Path,
    store: &LifecycleStore,
    instance_hint: Option<&str>,
) -> anyhow::Result<Reuse> {
    let entries = local_instance::select_entries(registry_dir, Some(dcc_type), instance_hint)?;
    let owning_operation = match store.find_owned(dcc_type, project) {
        Ok(owner) => owner,
        // With no live row an unreadable owner record cannot be reused, and
        // the start never needed it before a pending launch was tracked.
        Err(_) if entries.is_empty() => None,
        Err(error) => return Err(error),
    };
    let launch_pid = owning_operation.as_ref().and_then(running_launch_pid);
    let launched_by_owner = |entry: &ServiceEntry| {
        owning_operation
            .as_ref()
            .is_some_and(|owner| launched_by(entry, owner, launch_pid))
    };

    let matched: Vec<ServiceEntry> = entries
        .into_iter()
        .filter(|entry| {
            !has_contradictory_project(entry, project)
                && (launched_by_owner(entry)
                    || entry_project(entry).is_some_and(|bound| same_path(&bound, project)))
        })
        .collect();
    if matched.is_empty() {
        // An owned launch is still starting while its process runs and has
        // not registered. Checked only after matching rows, so a late
        // registration is claimed rather than waited for; a host that
        // registered under another project is not starting any more.
        let pending = owning_operation
            .as_ref()
            .filter(|owner| owner.owned && owner.instance_id.is_none() && launch_pid.is_some());
        if let Some(pending) = pending
            && !local_instance::select_entries(registry_dir, Some(dcc_type), None)?
                .iter()
                .any(launched_by_owner)
        {
            return Ok(Reuse::PendingOwner(pending.clone()));
        }
        return Ok(Reuse::None);
    }
    let stopping: Vec<String> = matched
        .iter()
        .filter(|entry| store.is_stopping(&entry.instance_id))
        .map(|entry| {
            format!(
                "{}:{}",
                entry.dcc_type,
                local_instance::instance_short(entry)
            )
        })
        .collect();
    if !stopping.is_empty() {
        return Ok(Reuse::Stopping(stopping));
    }

    let routable: Vec<ServiceEntry> = matched
        .iter()
        .filter(|entry| local_instance::direct_control_ready(entry))
        .cloned()
        .collect();
    let mut pool = routable;
    if pool.is_empty() {
        pool = matched;
    }
    if pool.len() > 1 {
        return Ok(Reuse::Ambiguous(
            pool.iter()
                .map(|entry| {
                    format!(
                        "{}:{}",
                        entry.dcc_type,
                        local_instance::instance_short(entry)
                    )
                })
                .collect(),
        ));
    }
    let entry = pool.remove(0);
    let launched_by_owner = launched_by_owner(&entry);
    Ok(Reuse::Instance {
        entry,
        owning_operation,
        launched_by_owner,
    })
}

/// Seconds a process start time may trail the record of its pid. Covers
/// clock rounding; a process that started later only reuses the pid.
const PID_RECORD_SLACK_SECS: u64 = 2;

/// The pid `operation` recorded, while that process still runs. A running
/// process that started after the operation was last recorded only reuses
/// the pid of a process that is gone.
fn running_launch_pid(operation: &LifecycleOperation) -> Option<u32> {
    let pid = operation.pid?;
    let started = system_time_to_unix_secs(running_process_started_at(pid)?)?;
    let recorded = operation
        .pid_recorded_at_unix
        .unwrap_or(operation.updated_at_unix);
    started_by_record(started, recorded).then_some(pid)
}

/// A process that started by `recorded_unix` (within the clock slack) can be
/// the one a record of its pid names; one that started later cannot.
fn started_by_record(started_unix: u64, recorded_unix: u64) -> bool {
    started_unix <= recorded_unix.saturating_add(PID_RECORD_SLACK_SECS)
}

/// Whether `entry` is the host `operation` launched: its row names the
/// operation, or its process is the one the operation recorded
/// (`launch_pid`, from [`running_launch_pid`]).
fn launched_by(
    entry: &ServiceEntry,
    operation: &LifecycleOperation,
    launch_pid: Option<u32>,
) -> bool {
    entry_metadata(entry, OPERATION_METADATA_KEYS) == Some(operation.operation_id.as_str())
        || launch_pid.is_some_and(|pid| entry.pid == Some(pid) || entry.host_pid == Some(pid))
}

/// Record a late registration on the owned launch that started it, so the
/// guarded stop path can reach the instance. The launch's own caller may still
/// be writing its outcome to the same record, so the change is applied to the
/// current record under the store's record lock.
pub(crate) fn claim_late_registration(
    store: &LifecycleStore,
    operation_id: &str,
    entry: &ServiceEntry,
) -> anyhow::Result<()> {
    store.modify(operation_id, |owner| {
        if !owner.owned || owner.instance_id.is_some() {
            return Ok(false);
        }
        owner.instance_id = Some(entry.instance_id.to_string());
        if owner.pid.is_none() {
            // The pid the ownership checks compare: the host's, when the row
            // is a sidecar's.
            owner.record_pid(entry.host_pid.or(entry.pid));
        }
        owner.blocking_state = Some(
            classify_blocking_state(&entry.metadata)
                .as_str()
                .to_string(),
        );
        owner.touch();
        Ok(true)
    })?;
    Ok(())
}

// ── Registration wait ──────────────────────────────────────────────────────

struct Registration {
    entry: Option<ServiceEntry>,
    attempts: u64,
    unbound_instances: Vec<Value>,
    other_project_instances: Vec<Value>,
}

async fn wait_for_registration(
    registry_dir: &Path,
    dcc_type: &str,
    project: &Path,
    operation_id: &str,
    pid: Option<u32>,
    timeout: Duration,
    interval: Duration,
) -> anyhow::Result<Registration> {
    let started = Instant::now();
    let interval = interval.max(Duration::from_millis(50));
    let mut attempts = 0_u64;
    loop {
        attempts += 1;
        let entries = local_instance::select_entries(registry_dir, Some(dcc_type), None)?;
        let (unbound, others) = classify_neighbours(&entries, project);
        let entry = select_registration(&entries, project, operation_id, pid);
        let last = Registration {
            entry: entry.clone(),
            attempts,
            unbound_instances: unbound,
            other_project_instances: others,
        };
        if entry.is_some() || started.elapsed() >= timeout {
            return Ok(last);
        }
        tokio::time::sleep(interval).await;
    }
}

/// Contradictory project metadata always wins over prior launch evidence.
/// Unbound legacy rows may still match the operation ID or launched PID.
fn select_registration(
    entries: &[ServiceEntry],
    project: &Path,
    operation_id: &str,
    pid: Option<u32>,
) -> Option<ServiceEntry> {
    let entries: Vec<_> = entries
        .iter()
        .filter(|entry| !has_contradictory_project(entry, project))
        .cloned()
        .collect();
    if let Some(entry) = entries
        .iter()
        .find(|entry| entry_metadata(entry, OPERATION_METADATA_KEYS) == Some(operation_id))
    {
        return Some(entry.clone());
    }
    if let Some(entry) = pid.and_then(|pid| {
        entries
            .iter()
            .find(|entry| entry.pid == Some(pid) || entry.host_pid == Some(pid))
    }) {
        return Some(entry.clone());
    }
    let bound: Vec<&ServiceEntry> = entries
        .iter()
        .filter(|entry| entry_project(entry).is_some_and(|bound| same_path(&bound, project)))
        .collect();
    match bound.as_slice() {
        [] => None,
        [entry] => Some((*entry).clone()),
        many => many
            .iter()
            .find(|entry| local_instance::direct_control_ready(entry))
            .or_else(|| many.first())
            .map(|entry| (*entry).clone()),
    }
}

fn has_contradictory_project(entry: &ServiceEntry, project: &Path) -> bool {
    PROJECT_METADATA_KEYS
        .iter()
        .filter_map(|key| entry_metadata(entry, &[*key]))
        .any(|bound| !same_path(Path::new(bound), project))
}

/// Split same-DCC neighbours into instances Core cannot bind to a project and
/// instances explicitly bound to a different project. Neither is ever reused.
fn classify_neighbours(entries: &[ServiceEntry], project: &Path) -> (Vec<Value>, Vec<Value>) {
    let mut unbound = Vec::new();
    let mut others = Vec::new();
    for entry in entries {
        match entry_project(entry) {
            None => unbound.push(neighbour(entry, None)),
            Some(bound) if !same_path(&bound, project) => {
                others.push(neighbour(entry, Some(bound.display().to_string())))
            }
            Some(_) => {}
        }
    }
    (unbound, others)
}

fn neighbour(entry: &ServiceEntry, project: Option<String>) -> Value {
    json!({
        "dcc_type": entry.dcc_type,
        "instance_id": entry.instance_id.to_string(),
        "instance_short": local_instance::instance_short(entry),
        "pid": entry.pid,
        "host_pid": entry.host_pid,
        "project": project,
        "direct_control_ready": local_instance::direct_control_ready(entry),
    })
}

// ── Process launch ─────────────────────────────────────────────────────────

/// Spawn the host of `plan`, bound to `project` when there is one. A host
/// started without a project runs in the plan's directory, else the home
/// directory.
fn spawn_host(
    plan: &LaunchPlan,
    dcc_type: &str,
    project: Option<&Path>,
    operation_id: &str,
    registry_dir: &Path,
) -> std::io::Result<std::process::Child> {
    let mut command = Command::new(&plan.argv[0]);
    meshy_dcc_gateway_ensure::remove_inherited_host_ui_target(&mut command);
    // Belt and braces: the process launching the host already removed a
    // staged-update request from its environment at start-up.
    meshy_dcc_gateway_ensure::remove_inherited_staged_update_request(&mut command);
    command.args(plan.argv.iter().skip(1));
    let home = dirs::home_dir();
    let cwd = plan
        .cwd
        .as_deref()
        .filter(|path| path.is_dir())
        .or(project)
        .or(home.as_deref().filter(|path| path.is_dir()));
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    // One operation ID spans launch → registration → bootstrap → readiness, so
    // the adapter can stamp it into its registry row.
    command.env(OPERATION_ID_ENV, operation_id);
    match project {
        Some(project) => command.env(PROJECT_ENV, project.display().to_string()),
        None => command.env_remove(PROJECT_ENV),
    };
    command.env(DCC_TYPE_ENV, dcc_type);
    // Register in the registry this launch waits on. Connectors built before
    // the user registry fall back to the temp-dir registry, which another
    // process's temp directory would hide.
    command.env(meshy_dcc_paths::ENV_REGISTRY_DIR, registry_dir);
    #[cfg(target_os = "linux")]
    command.envs(display_of_the_session(
        |name| std::env::var_os(name).is_some(),
        meshy_dcc_gateway_ensure::systemd::user_environment,
    ));
    // Detached GUI host: inheriting the CLI's pipes would make the command
    // appear to hang for the lifetime of the DCC.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // launchd ends the process group of the background service with it, so
        // in that group the app would close, unsaved work and all, whenever the
        // service stops, restarts or crashes.
        command.process_group(0);
    }
    command.spawn()
}

/// The display a host needs when this process has none: the background service
/// starts before the desktop session tells systemd which display it uses.
#[cfg(any(target_os = "linux", test))]
fn display_of_the_session(
    is_set: impl Fn(&str) -> bool,
    session: impl FnOnce() -> std::collections::HashMap<String, String>,
) -> Vec<(String, String)> {
    if is_set("DISPLAY") || is_set("WAYLAND_DISPLAY") {
        return Vec::new();
    }
    let needed = ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"];
    session()
        .into_iter()
        .filter(|(name, _)| needed.contains(&name.as_str()))
        .collect()
}

// ── Report assembly ────────────────────────────────────────────────────────

fn mark_outcome_unknown(value: &mut Value) {
    value["category"] = Value::from(CATEGORY_OUTCOME_UNKNOWN);
    value["reason"] = Value::from(CATEGORY_OUTCOME_UNKNOWN);
    value["retryable"] = Value::Bool(false);
}

struct ReportContext<'a> {
    dcc_type: &'a str,
    requested_project: &'a Path,
    project: Option<&'a Path>,
    operation_id: &'a str,
    registry_dir: &'a Path,
    store: &'a LifecycleStore,
    started: Instant,
    dry_run: bool,
    authorized: bool,
    invocation: &'a Invocation,
}

impl<'a> ReportContext<'a> {
    fn with_project(self, project: &'a Path) -> Self {
        Self {
            project: Some(project),
            ..self
        }
    }

    fn project(&self) -> &Path {
        self.project.unwrap_or(self.requested_project)
    }

    fn base(&self) -> Value {
        json!({
            "schema_version": START_INSTANCE_REPORT_SCHEMA_VERSION,
            "operation_id": self.operation_id,
            "dcc_type": self.dcc_type,
            "project": self.requested_project.display().to_string(),
            "project_canonical": self.project().display().to_string(),
            "elapsed_ms": self.started.elapsed().as_millis() as u64,
            "dry_run": self.dry_run,
            "authorized": self.authorized,
            "registry_dir": self.registry_dir,
            "lifecycle_dir": self.store.dir(),
            "source": "local_start_instance",
        })
    }

    fn set_blocking_state(&self, value: &mut Value, blocking: BlockingState) {
        value["blocking_state"] = Value::from(blocking.as_str());
        value["retryable"] = Value::Bool(blocking.retryable());
        match blocking {
            BlockingState::AmbiguousReuse => value["reason"] = Value::from(AMBIGUOUS_INSTANCE),
            BlockingState::RestartRequired => value["reason"] = Value::from(HOST_RESTART_REQUIRED),
            _ => {}
        }
        let launch = if value["owned"] != true {
            None
        } else if value["launched"] == true {
            Some(self.operation_id)
        } else {
            value["converged_on_operation_id"].as_str()
        };
        value["next_action"] =
            blocking.next_action(self.dcc_type, Some(self.project()), launch, self.invocation);
    }

    fn failure(
        &self,
        stage: LaunchStage,
        blocking: BlockingState,
        message: String,
        diagnostics: Value,
    ) -> Value {
        let mut value = self.base();
        value["ok"] = Value::Bool(false);
        value["ready"] = Value::Bool(false);
        value["launched"] = Value::Bool(false);
        value["reused"] = Value::Bool(false);
        value["owned"] = Value::Bool(false);
        value["stage"] = Value::String(stage.as_str().to_string());
        value["timeout_stage"] = Value::String(stage.as_str().to_string());
        value["message"] = Value::String(message);
        value["instance"] = Value::Null;
        value["instance_id"] = Value::Null;
        value["instance_short"] = Value::Null;
        value["mcp_url"] = Value::Null;
        value["dispatch_state"] = Value::Null;
        value["converged_on_operation_id"] = Value::Null;
        value["diagnostics"] = diagnostics;
        self.set_blocking_state(&mut value, blocking);
        value
    }

    /// The project path was refused, so nothing was started. `blocking_state`
    /// stays `project_not_found` for every cause; `reason` tells them apart.
    fn rejected_project(&self, error: ProjectPathError) -> Value {
        let mut value = self.failure(
            LaunchStage::ProjectBinding,
            BlockingState::ProjectNotFound,
            error.to_string(),
            json!({}),
        );
        error.write_details(&mut value);
        value
    }

    fn dry_run(&self, plan: &LaunchPlan) -> Value {
        let mut value = self.base();
        value["ok"] = Value::Bool(true);
        value["ready"] = Value::Bool(false);
        value["launched"] = Value::Bool(false);
        value["reused"] = Value::Bool(false);
        value["stage"] = Value::String(LaunchStage::ResolvePlan.as_str().to_string());
        value["timeout_stage"] = Value::Null;
        value["blocking_state"] = Value::String(BlockingState::None.as_str().to_string());
        value["would_launch"] = Value::Bool(true);
        value["launch_plan"] = plan.summary();
        value["message"] = Value::String(format!(
            "dry run resolved a launch plan for '{}'; re-run with --yes to launch",
            self.dcc_type
        ));
        value["next_action"] = BlockingState::AuthorizationRequired.next_action(
            self.dcc_type,
            Some(self.project()),
            Some(self.operation_id),
            self.invocation,
        );
        value
    }

    #[allow(clippy::too_many_arguments)]
    fn terminal(
        &self,
        entry: &ServiceEntry,
        reused: bool,
        ready: bool,
        plan: &LaunchPlan,
        operation: &LifecycleOperation,
        attempts: u64,
        readiness: Option<&Value>,
    ) -> Value {
        let instance = local_instance::instance_to_value(entry.clone()).unwrap_or_else(|_| {
            json!({
                "instance_id": entry.instance_id.to_string(),
                "dcc_type": entry.dcc_type,
            })
        });
        let dispatch_state = instance
            .pointer("/direct_control/dispatch_status")
            .cloned()
            .unwrap_or(Value::Null);
        let diagnostics = instance
            .pointer("/direct_control/diagnostics")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let window_handle = entry_metadata(entry, WINDOW_HANDLE_METADATA_KEYS).map(str::to_string);
        let host_progress: Value = HOST_PROGRESS_METADATA_KEYS
            .iter()
            .filter_map(|key| {
                entry
                    .metadata
                    .get(*key)
                    .map(|value| ((*key).to_string(), Value::String(value.clone())))
            })
            .collect::<serde_json::Map<String, Value>>()
            .into();

        let mut value = self.base();
        value["ok"] = Value::Bool(ready);
        value["ready"] = Value::Bool(ready);
        value["launched"] = Value::Bool(operation.launched);
        value["reused"] = Value::Bool(reused);
        value["owned"] = Value::Bool(operation.owned);
        value["executable"] = Value::String(plan.executable.display().to_string());
        value["argv"] = Value::from(plan.argv.clone());
        value["version"] = plan
            .version
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null);
        value["launch_plan_source"] = Value::String(plan.source.as_str().to_string());
        value["launch_plan_path"] = plan
            .plan_path
            .clone()
            .map(|path| Value::String(path.display().to_string()))
            .unwrap_or(Value::Null);
        value["pid"] = operation.pid.map(Value::from).unwrap_or(Value::Null);
        value["window_handle"] = window_handle.map(Value::String).unwrap_or(Value::Null);
        value["instance"] = instance;
        value["instance_id"] = Value::String(entry.instance_id.to_string());
        value["instance_short"] = Value::String(local_instance::instance_short(entry));
        value["mcp_url"] = Value::String(local_instance::mcp_url(entry));
        value["readyz_url"] = Value::String(local_instance::readyz_url(entry));
        value["dispatch_state"] = dispatch_state;
        value["host_progress"] = host_progress;
        value["attempts"] = Value::from(attempts);
        value["diagnostics"] = diagnostics;
        if let Some(readiness) = readiness {
            value["readiness"] = readiness.get("readiness").cloned().unwrap_or(Value::Null);
            value["missing"] = readiness
                .get("missing")
                .cloned()
                .unwrap_or_else(|| json!([]));
            value["readiness_attempts"] = readiness
                .get("attempts")
                .and_then(Value::as_u64)
                .map(Value::from)
                .unwrap_or(Value::Null);
        } else {
            value["readiness"] = Value::Null;
            value["missing"] = json!([]);
        }
        if ready {
            value["stage"] = Value::String(LaunchStage::Terminal.as_str().to_string());
            value["timeout_stage"] = Value::Null;
        } else {
            let stage = if readiness.is_some() {
                LaunchStage::Readiness
            } else {
                LaunchStage::Registration
            };
            value["stage"] = Value::String(stage.as_str().to_string());
            value["timeout_stage"] = Value::String(stage.as_str().to_string());
        }
        value
    }
}

// ── Shared path / metadata helpers ─────────────────────────────────────────

/// `std::fs::canonicalize` returns `\\?\`-prefixed paths on Windows. Reports
/// and suggested commands are operator-facing, so drop the prefix: the path
/// stays absolute and canonical, and `same_path` still matches it against a
/// freshly canonicalized one.
fn readable_path(path: &Path) -> PathBuf {
    let text = path.display().to_string();
    text.strip_prefix(r"\\?\")
        .map(PathBuf::from)
        .unwrap_or_else(|| path.to_path_buf())
}

pub fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    let left = std::fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf());
    let right = std::fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf());
    left == right
        || left
            .display()
            .to_string()
            .eq_ignore_ascii_case(&right.display().to_string())
}

/// Whether `start-instance` on this machine launched the process behind `entry`:
/// its row names a launch operation that is recorded locally as owned.
pub fn launched_here(registry_dir: &Path, entry: &ServiceEntry) -> bool {
    entry_metadata(entry, OPERATION_METADATA_KEYS).is_some_and(|operation_id| {
        LifecycleStore::new(registry_dir)
            .load(operation_id)
            .ok()
            .flatten()
            .is_some_and(|operation| operation.owned)
    })
}

pub fn entry_metadata<'a>(entry: &'a ServiceEntry, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        entry
            .metadata
            .get(*key)
            .map(String::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                entry
                    .extras
                    .get(*key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            })
    })
}

pub fn entry_project(entry: &ServiceEntry) -> Option<PathBuf> {
    let project = PathBuf::from(entry_metadata(entry, PROJECT_METADATA_KEYS)?);
    (!has_contradictory_project(entry, &project)).then_some(project)
}

/// Redacted operation summary reused by `stop-instance` reports.
pub fn operation_summary(operation: &LifecycleOperation) -> Value {
    json!({
        "schema_version": LIFECYCLE_OPERATION_SCHEMA_VERSION,
        "operation_id": operation.operation_id,
        "dcc_type": operation.dcc_type,
        "project": operation.project,
        "pid": operation.pid,
        "launched": operation.launched,
        "owned": operation.owned,
        "instance_id": operation.instance_id,
        "binding_key": binding_key(&operation.dcc_type, &operation.project),
        "created_at_unix": operation.created_at_unix,
        "updated_at_unix": operation.updated_at_unix,
    })
}

#[cfg(test)]
#[path = "instance_launch_tests.rs"]
mod tests;
