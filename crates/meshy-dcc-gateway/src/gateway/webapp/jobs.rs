//! Bounded in-memory async job store and execution orchestration for `/webapp/v1/import`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use meshy_dcc_lifecycle::application::instance_launch::plan::{StatePlan, state_plan};
use meshy_dcc_lifecycle::domain::start_instance::StartInstanceRequest;
use parking_lot::RwLock;
use serde_json::Value;
use uuid::Uuid;

use super::asset_fetcher::AssetFetcher;
use super::core_adapter::{
    CoreAdapterExecutor, catalog_launch_template, launch_plan_file, normalize_dcc,
};
use super::legacy_bridge::LegacyBridgeExecutor;
use super::traits::{
    ImportExecutionOutcome, ImportExecutionRequest, ImportExecutor, StagedAsset, TargetSource,
};
use super::types::{
    ConflictPolicy, JobStatus, JobStatusResponse, TargetTransport, ValidatedImportRequest,
    WebappTarget,
};

/// Maximum completed/active jobs retained in memory.
const MAX_JOBS: usize = 256;

/// Completed jobs older than this are pruned when inserting new jobs.
const JOB_RETENTION: Duration = Duration::from_secs(3600);

/// Internal state of one tracked webapp import job.
#[derive(Debug, Clone)]
pub struct JobRecord {
    pub job_id: String,
    pub request_id: String,
    pub status: JobStatus,
    pub stage: Option<String>,
    pub code: Option<String>,
    pub message: Option<String>,
    pub details: Option<Value>,
    pub readback: Option<Value>,
    pub instance_id: Option<String>,
    pub duration_ms: Option<u64>,
    pub retryable: Option<bool>,
    pub created_at: Instant,
    /// Original target + request + staged asset retained so `/resolve` can resume
    /// without re-downloading.
    pub target: Option<WebappTarget>,
    pub request: ValidatedImportRequest,
    pub staged_asset: Option<StagedAsset>,
}

impl JobRecord {
    #[must_use]
    pub fn to_response(&self) -> JobStatusResponse {
        let duration_ms = self.duration_ms.or_else(|| {
            Some(
                self.created_at
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            )
        });
        JobStatusResponse {
            job_id: self.job_id.clone(),
            request_id: self.request_id.clone(),
            status: self.status,
            stage: self.stage.clone(),
            code: self.code.clone(),
            message: self.message.clone(),
            details: self.details.clone(),
            readback: self.readback.clone(),
            instance_id: self.instance_id.clone(),
            duration_ms,
            retryable: self.retryable,
        }
    }
}

/// Thread-safe bounded job registry.
#[derive(Clone, Default)]
pub struct WebappJobStore {
    jobs: Arc<RwLock<HashMap<String, JobRecord>>>,
}

impl WebappJobStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, record: JobRecord) {
        let mut guard = self.jobs.write();
        prune_jobs(&mut guard);
        guard.insert(record.job_id.clone(), record);
    }

    #[must_use]
    pub fn get(&self, job_id: &str) -> Option<JobRecord> {
        self.jobs.read().get(job_id).cloned()
    }

    pub(crate) fn has_unfinished(&self) -> bool {
        self.jobs
            .read()
            .values()
            .any(|job| matches!(job.status, JobStatus::Running | JobStatus::NeedsAction))
    }

    pub fn update<F>(&self, job_id: &str, f: F) -> Option<JobRecord>
    where
        F: FnOnce(&mut JobRecord),
    {
        let mut guard = self.jobs.write();
        let entry = guard.get_mut(job_id)?;
        f(entry);
        Some(entry.clone())
    }
}

fn prune_jobs(jobs: &mut HashMap<String, JobRecord>) {
    let now = Instant::now();
    jobs.retain(|_, job| {
        job.status == JobStatus::Running
            || job.status == JobStatus::NeedsAction
            || now.duration_since(job.created_at) < JOB_RETENTION
    });
    if jobs.len() >= MAX_JOBS {
        let mut finished: Vec<(String, Instant)> = jobs
            .iter()
            .filter(|(_, j)| j.status == JobStatus::Ok || j.status == JobStatus::Error)
            .map(|(k, j)| (k.clone(), j.created_at))
            .collect();
        finished.sort_by_key(|(_, created)| *created);
        let to_remove = jobs.len().saturating_sub(MAX_JOBS - 1);
        for (id, _) in finished.into_iter().take(to_remove) {
            jobs.remove(&id);
        }
    }
}

/// Allocate a new job record for an already-resolved live target and spawn its
/// background execution task.
pub(crate) fn spawn_import_job(
    jobs: WebappJobStore,
    fetcher: AssetFetcher,
    core_executor: CoreAdapterExecutor,
    legacy_executor: LegacyBridgeExecutor,
    target: WebappTarget,
    request: ValidatedImportRequest,
) -> (String, String) {
    let job_id = format!("job-{}", Uuid::new_v4().simple());
    let initial_stage = match target.transport {
        TargetTransport::CoreAdapter => "downloading",
        TargetTransport::LegacyPlugin => "importing",
    };

    let record = JobRecord {
        job_id: job_id.clone(),
        request_id: request.request_id.clone(),
        status: JobStatus::Running,
        stage: Some(initial_stage.to_string()),
        code: None,
        message: None,
        details: None,
        readback: None,
        instance_id: Some(target.instance_id.clone()),
        duration_ms: None,
        retryable: None,
        created_at: Instant::now(),
        target: Some(target.clone()),
        request: request.clone(),
        staged_asset: None,
    };
    jobs.insert(record);

    let spawned_job_id = job_id.clone();
    tokio::spawn(async move {
        let staged_asset = match target.transport {
            TargetTransport::CoreAdapter => {
                match fetcher
                    .fetch_and_stage(
                        &request.url,
                        &request.request_id,
                        &request.format,
                        request.name.as_deref(),
                        Some(target.import_contract.max_file_size_mb),
                    )
                    .await
                {
                    Ok(staged) => {
                        jobs.update(&spawned_job_id, |job| {
                            job.stage = Some("importing".to_string());
                            job.staged_asset = Some(staged.clone());
                        });
                        Some(staged)
                    }
                    Err(err) => {
                        jobs.update(&spawned_job_id, |job| {
                            job.status = JobStatus::Error;
                            job.stage = Some("downloading".to_string());
                            job.code = Some(err.error_code().to_string());
                            job.message = Some(err.to_string());
                            job.retryable = Some(err.is_retryable());
                            job.duration_ms = Some(
                                job.created_at
                                    .elapsed()
                                    .as_millis()
                                    .min(u128::from(u64::MAX))
                                    as u64,
                            );
                        });
                        return;
                    }
                }
            }
            TargetTransport::LegacyPlugin => None,
        };

        let exec_request = ImportExecutionRequest {
            request_id: request.request_id.clone(),
            dcc_type: request.dcc_type.clone(),
            url: request.url.clone(),
            format: request.format.clone(),
            name: request.name.clone(),
            animation: request.animation,
            frame_rate: request.frame_rate,
            sim_ready: request.sim_ready.clone(),
            conflict_policy: request.conflict_policy,
            staged_asset,
        };

        let outcome = match target.transport {
            TargetTransport::CoreAdapter => {
                core_executor.execute_import(&target, &exec_request).await
            }
            TargetTransport::LegacyPlugin => {
                legacy_executor.execute_import(&target, &exec_request).await
            }
        };

        apply_execution_outcome(&jobs, &spawned_job_id, outcome);
    });

    (job_id, initial_stage.to_string())
}

/// Spawn a background job that first auto-launches a global installed host
/// (only after `auto_launch_confirmed == true`) and then downloads and imports.
pub(crate) fn spawn_auto_launch_import_job(
    jobs: WebappJobStore,
    fetcher: AssetFetcher,
    core_executor: CoreAdapterExecutor,
    legacy_executor: LegacyBridgeExecutor,
    registry_dir: std::path::PathBuf,
    request: ValidatedImportRequest,
) -> (String, String) {
    let job_id = format!("job-{}", Uuid::new_v4().simple());
    let initial_stage = "launching_host".to_string();

    let record = JobRecord {
        job_id: job_id.clone(),
        request_id: request.request_id.clone(),
        status: JobStatus::Running,
        stage: Some(initial_stage.clone()),
        code: None,
        message: None,
        details: None,
        readback: None,
        instance_id: None,
        duration_ms: None,
        retryable: None,
        created_at: Instant::now(),
        target: None,
        request: request.clone(),
        staged_asset: None,
    };
    jobs.insert(record);

    let spawned_job_id = job_id.clone();
    tokio::spawn(async move {
        let transition = meshy_dcc_paths::transition_registry_dir(&registry_dir);
        let launched_instance_id = if let Some(launch_request) =
            recorded_launch_request(&registry_dir, transition.as_deref(), &request.dcc_type)
        {
            // Fast path when a launch plan file is already published (either by
            // `meshy-dcc install`, an older install in the transition registry,
            // or an isolated test fixture).
            match launch_via_lifecycle_or_plan(launch_request).await {
                Ok(instance_id) => instance_id,
                Err((code, msg, retryable)) => {
                    fail_launch_job(&jobs, &spawned_job_id, code, msg, retryable);
                    return;
                }
            }
        } else {
            // Real-host path when `/tmp` registry launch plans were cleared or not yet
            // written: resolve the host binary via the bundled catalog & invoke
            // `meshy_dcc_lifecycle::application::instance_launch::start_instance`.
            match launch_global_host_via_lifecycle(&registry_dir, &request.dcc_type).await {
                Ok(instance_id) => instance_id,
                Err((code, msg, retryable)) => {
                    fail_launch_job(&jobs, &spawned_job_id, code, msg, retryable);
                    return;
                }
            }
        };

        // Wait up to 90 seconds for the launched host to register with the gateway.
        let deadline = Instant::now() + Duration::from_secs(90);
        let dcc_key = normalize_dcc(&request.dcc_type);
        let mut target: Option<WebappTarget> = None;
        while Instant::now() < deadline {
            let live = core_executor
                .discover_targets(&std::collections::HashSet::new())
                .await;
            if let Some(ref expected_id) = launched_instance_id
                && let Some(found) = live.iter().find(|t| &t.instance_id == expected_id).cloned()
            {
                target = Some(found);
                break;
            }
            if let Some(found) = live.into_iter().find(|t| t.dcc_type == dcc_key) {
                target = Some(found);
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        let Some(target) = target else {
            fail_launch_job(
                &jobs,
                &spawned_job_id,
                "launch_timeout",
                format!(
                    "launched {} did not connect to gateway within timeout",
                    request.dcc_type
                ),
                true,
            );
            return;
        };

        jobs.update(&spawned_job_id, |job| {
            job.stage = Some("downloading".to_string());
            job.instance_id = Some(target.instance_id.clone());
            job.target = Some(target.clone());
        });

        let staged = match fetcher
            .fetch_and_stage(
                &request.url,
                &request.request_id,
                &request.format,
                request.name.as_deref(),
                Some(target.import_contract.max_file_size_mb),
            )
            .await
        {
            Ok(staged) => {
                jobs.update(&spawned_job_id, |job| {
                    job.stage = Some("importing".to_string());
                    job.staged_asset = Some(staged.clone());
                });
                staged
            }
            Err(err) => {
                jobs.update(&spawned_job_id, |job| {
                    job.status = JobStatus::Error;
                    job.stage = Some("downloading".to_string());
                    job.code = Some(err.error_code().to_string());
                    job.message = Some(err.to_string());
                    job.retryable = Some(err.is_retryable());
                    job.duration_ms = Some(
                        job.created_at
                            .elapsed()
                            .as_millis()
                            .min(u128::from(u64::MAX)) as u64,
                    );
                });
                return;
            }
        };

        let exec_request = ImportExecutionRequest {
            request_id: request.request_id.clone(),
            dcc_type: request.dcc_type.clone(),
            url: request.url.clone(),
            format: request.format.clone(),
            name: request.name.clone(),
            animation: request.animation,
            frame_rate: request.frame_rate,
            sim_ready: request.sim_ready.clone(),
            conflict_policy: request.conflict_policy,
            staged_asset: Some(staged),
        };

        let outcome = match target.transport {
            TargetTransport::CoreAdapter => {
                core_executor.execute_import(&target, &exec_request).await
            }
            TargetTransport::LegacyPlugin => {
                legacy_executor.execute_import(&target, &exec_request).await
            }
        };

        apply_execution_outcome(&jobs, &spawned_job_id, outcome);
    });

    (job_id, initial_stage)
}

/// Resume a `needs_action` job using its already-staged asset (no re-download!).
pub(crate) fn spawn_resolve_job(
    jobs: WebappJobStore,
    core_executor: CoreAdapterExecutor,
    job_id: String,
    target: WebappTarget,
    request: ValidatedImportRequest,
    staged_asset: StagedAsset,
    conflict_policy: ConflictPolicy,
) {
    jobs.update(&job_id, |job| {
        job.status = JobStatus::Running;
        job.stage = Some("importing".to_string());
        job.code = None;
        job.message = None;
        job.details = None;
        job.retryable = None;
        job.request.conflict_policy = conflict_policy;
    });

    tokio::spawn(async move {
        let exec_request = ImportExecutionRequest {
            request_id: request.request_id,
            dcc_type: request.dcc_type,
            url: request.url,
            format: request.format,
            name: request.name,
            animation: request.animation,
            frame_rate: request.frame_rate,
            sim_ready: request.sim_ready,
            conflict_policy,
            staged_asset: Some(staged_asset),
        };
        let outcome = core_executor.execute_import(&target, &exec_request).await;
        apply_execution_outcome(&jobs, &job_id, outcome);
    });
}

fn apply_execution_outcome(jobs: &WebappJobStore, job_id: &str, outcome: ImportExecutionOutcome) {
    jobs.update(job_id, |job| {
        let elapsed = job
            .created_at
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        match outcome {
            ImportExecutionOutcome::Ok { readback, message } => {
                job.status = JobStatus::Ok;
                job.stage = Some("completed".to_string());
                job.code = None;
                job.message = message;
                job.details = None;
                job.readback = readback;
                job.retryable = None;
                job.duration_ms = Some(elapsed);
            }
            ImportExecutionOutcome::NeedsAction {
                code,
                message,
                details,
            } => {
                job.status = JobStatus::NeedsAction;
                job.stage = Some("awaiting_resolution".to_string());
                job.code = Some(code);
                job.message = Some(message);
                job.details = Some(details);
                job.retryable = None;
                job.duration_ms = Some(elapsed);
            }
            ImportExecutionOutcome::Error {
                code,
                message,
                details,
                retryable,
            } => {
                job.status = JobStatus::Error;
                job.code = Some(code);
                job.message = Some(message);
                job.details = details;
                job.retryable = Some(retryable);
                job.duration_ms = Some(elapsed);
            }
        }
    });
}

fn fail_launch_job(
    jobs: &WebappJobStore,
    job_id: &str,
    code: &str,
    message: String,
    retryable: bool,
) {
    jobs.update(job_id, |job| {
        job.status = JobStatus::Error;
        job.stage = Some("launching_host".to_string());
        job.code = Some(code.to_string());
        job.message = Some(message);
        job.retryable = Some(retryable);
        job.duration_ms = Some(
            job.created_at
                .elapsed()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        );
    });
}

fn recorded_launch_request(
    registry_dir: &Path,
    transition: Option<&Path>,
    dcc_type: &str,
) -> Option<StartInstanceRequest> {
    let launch_plan = match state_plan(registry_dir, transition, dcc_type)? {
        StatePlan::Own(path) => Some(path),
        // `start_instance` reads the transition registry's plan itself, through
        // checked handles, and reports one it cannot read; its path is not
        // handed on to be opened.
        StatePlan::Transition { .. } | StatePlan::TransitionUnreadable(_) => None,
    };
    Some(start_instance_request(registry_dir, dcc_type, launch_plan))
}

/// Launch via `meshy_dcc_lifecycle::application::instance_launch::start_instance`
/// when `plan_path` conforms to `LaunchPlanDocument`, falling back to `launch_from_plan`
/// only for lightweight test fixtures without `schema_version` in the registry
/// itself. A transition registry plan is always resolved by `start_instance`.
async fn launch_via_lifecycle_or_plan(
    request: StartInstanceRequest,
) -> Result<Option<String>, (&'static str, String, bool)> {
    let Some(plan_path) = request.launch_plan.as_deref() else {
        return run_lifecycle_start_instance(request).await;
    };
    let has_schema_version = std::fs::read_to_string(plan_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|doc| doc.get("schema_version").and_then(Value::as_u64))
        .is_some();

    if !has_schema_version {
        launch_from_plan(plan_path).map_err(|err| ("launch_failed", err, false))?;
        return Ok(None);
    }

    run_lifecycle_start_instance(request).await
}

/// Discover the installed host binary from the bundled catalog's `dcc_paths`,
/// write a canonical `LaunchPlanDocument`, and invoke Core's `start_instance`.
async fn launch_global_host_via_lifecycle(
    registry_dir: &std::path::Path,
    dcc_type: &str,
) -> Result<Option<String>, (&'static str, String, bool)> {
    let Some(argv) = catalog_launch_template(dcc_type) else {
        return Err((
            "launch_failed",
            format!("no auto-launch template is declared in the catalog for '{dcc_type}'"),
            false,
        ));
    };

    let target_key =
        meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(dcc_type);
    let observed = tokio::task::spawn_blocking(move || {
        meshy_dcc_lifecycle::application::install::InstallService::bundled().observe_software(None)
    })
    .await
    .map_err(|err| {
        (
            "launch_failed",
            format!("host detection task failed: {err}"),
            false,
        )
    })?
    .map_err(|err| {
        (
            "launch_failed",
            format!("host detection failed: {err}"),
            false,
        )
    })?;

    let executable = observed
        .get("software")
        .and_then(Value::as_array)
        .and_then(|rows| {
            rows.iter().find(|row| {
                row.get("dcc_type")
                    .and_then(Value::as_str)
                    .is_some_and(|d| {
                        meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(
                            d,
                        ) == target_key
                    })
            })
        })
        .and_then(|row| row.get("candidates").and_then(Value::as_array))
        .and_then(|cands| {
            cands.iter().find_map(|cand| {
                let p = cand.get("path").and_then(Value::as_str)?;
                let path = std::path::PathBuf::from(p);
                path.is_file().then_some(path)
            })
        })
        .ok_or_else(|| {
            (
                "launch_failed",
                format!(
                    "could not locate an installed executable for '{dcc_type}'; open {dcc_type} manually and retry"
                ),
                false,
            )
        })?;

    let plan_path = launch_plan_file(registry_dir, dcc_type);
    if let Some(parent) = plan_path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            (
                "launch_failed",
                format!("failed to create launch-plans directory: {err}"),
                false,
            )
        })?;
    }
    let document = serde_json::json!({
        "schema_version": meshy_dcc_lifecycle::domain::start_instance::LAUNCH_PLAN_SCHEMA_VERSION,
        "dcc_type": dcc_type,
        "executable": executable,
        "argv": argv,
        "project_markers": [],
    });
    let payload = serde_json::to_string_pretty(&document).map_err(|err| {
        (
            "launch_failed",
            format!("failed to serialize launch plan: {err}"),
            false,
        )
    })?;
    std::fs::write(&plan_path, payload).map_err(|err| {
        (
            "launch_failed",
            format!("failed to write launch plan: {err}"),
            false,
        )
    })?;

    run_lifecycle_start_instance(start_instance_request(
        registry_dir,
        dcc_type,
        Some(plan_path),
    ))
    .await
}

fn start_instance_request(
    registry_dir: &Path,
    dcc_type: &str,
    launch_plan: Option<PathBuf>,
) -> StartInstanceRequest {
    StartInstanceRequest {
        dcc_type: dcc_type.to_string(),
        project: registry_dir.join("webapp-auto-launch"),
        launch_plan,
        version: None,
        wait_ready: true,
        timeout: Duration::from_secs(90),
        interval: Duration::from_millis(500),
        required: Vec::new(),
        authorized: true,
        dry_run: false,
        registry_dir: registry_dir.to_path_buf(),
        instance_id: None,
        invocation: Default::default(),
    }
}

async fn run_lifecycle_start_instance(
    request: StartInstanceRequest,
) -> Result<Option<String>, (&'static str, String, bool)> {
    std::fs::create_dir_all(&request.project).map_err(|err| {
        (
            "launch_failed",
            format!("failed to prepare auto-launch workspace directory: {err}"),
            false,
        )
    })?;
    let report = meshy_dcc_lifecycle::application::instance_launch::start_instance(request)
        .await
        .map_err(|err| {
            (
                "launch_failed",
                format!("host auto-launch failed: {err}"),
                false,
            )
        })?;

    if report.get("ok").and_then(Value::as_bool) == Some(true) {
        let instance_id = report
            .pointer("/instance/instance_id")
            .or_else(|| report.get("instance_id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        return Ok(instance_id);
    }

    let blocking = report
        .get("blocking_state")
        .and_then(Value::as_str)
        .unwrap_or("launch_failed");
    let message = report
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("failed to launch host")
        .to_string();
    if blocking == "timeout" {
        Err(("launch_timeout", message, true))
    } else {
        Err(("launch_failed", message, false))
    }
}

fn launch_from_plan(plan_path: &std::path::Path) -> Result<(), String> {
    let raw = std::fs::read_to_string(plan_path)
        .map_err(|_| "no published launch plan found for this host".to_string())?;
    let doc: Value =
        serde_json::from_str(&raw).map_err(|err| format!("malformed launch plan: {err}"))?;
    let executable = doc
        .get("executable")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "launch plan missing executable".to_string())?;
    let argv: Vec<String> = doc
        .get("argv")
        .and_then(Value::as_array)
        .ok_or_else(|| "launch plan missing argv".to_string())?
        .iter()
        .filter_map(Value::as_str)
        .map(|token| token.replace("{executable}", executable))
        .collect();
    if argv.is_empty() {
        return Err("launch plan argv is empty".to_string());
    }
    if !std::path::Path::new(executable).exists() {
        return Err("recorded host executable is missing".to_string());
    }
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn()
        .map_err(|err| format!("failed to launch host process: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{launch_plan_file, recorded_launch_request};

    #[test]
    fn auto_launch_request_uses_the_plan_from_the_transition_registry() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("registry");
        let transition = dir.path().join("legacy");
        let legacy_plan = launch_plan_file(&transition, "blender");
        std::fs::create_dir_all(legacy_plan.parent().unwrap()).unwrap();
        std::fs::write(&legacy_plan, "{}").unwrap();

        let request = recorded_launch_request(&primary, Some(&transition), "blender")
            .expect("a plan in the transition registry must take the fast path");
        assert_eq!(request.launch_plan, None);
        assert_eq!(request.registry_dir, primary);
        assert!(!primary.exists());

        let own_plan = launch_plan_file(&primary, "blender");
        std::fs::create_dir_all(own_plan.parent().unwrap()).unwrap();
        std::fs::write(&own_plan, "{}").unwrap();
        let request = recorded_launch_request(&primary, Some(&transition), "blender").unwrap();
        assert_eq!(request.launch_plan, Some(own_plan));
    }

    /// A transition registry plan that passes the checks but cannot be read
    /// still takes the fast path, where the launch reports it, instead of the
    /// catalog path writing a plan to the registry that would shadow it.
    #[test]
    fn an_unreadable_transition_plan_is_not_replaced_by_a_catalog_plan() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("registry");
        let transition = dir.path().join("legacy");
        let legacy_plan = launch_plan_file(&transition, "blender");
        std::fs::create_dir_all(legacy_plan.parent().unwrap()).unwrap();
        std::fs::write(&legacy_plan, b"{\"dcc_type\": \"\xff\"}").unwrap();

        assert!(
            recorded_launch_request(&primary, Some(&transition), "blender").is_some(),
            "an unreadable plan must not look missing"
        );
        assert!(!primary.exists());
    }

    /// The auto-launch request does not name the transition registry's plan
    /// for the launch to open again: a plan swapped for an untrusted one after
    /// the request was made is not what the launch resolves.
    #[cfg(unix)]
    #[test]
    fn auto_launch_does_not_reopen_a_swapped_transition_plan() {
        use meshy_dcc_lifecycle::application::instance_launch::plan::{PlanResolution, resolve};
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("registry");
        let transition = dir.path().join("legacy");
        let plan = |executable: &std::path::Path| {
            std::fs::write(executable, b"x").unwrap();
            serde_json::json!({
                "schema_version": 1,
                "dcc_type": "blender",
                "executable": executable.display().to_string(),
                "argv": ["{executable}"],
            })
            .to_string()
        };
        let legacy_plan = launch_plan_file(&transition, "blender");
        std::fs::create_dir_all(legacy_plan.parent().unwrap()).unwrap();
        std::fs::write(&legacy_plan, plan(&dir.path().join("Blender"))).unwrap();
        let open = dir.path().join("open");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::write(open.join("blender.json"), plan(&dir.path().join("Other"))).unwrap();
        std::fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .unwrap();

        let request = recorded_launch_request(&primary, Some(&transition), "blender")
            .expect("a plan in the transition registry must take the fast path");
        let plans = legacy_plan.parent().unwrap();
        std::fs::rename(plans, dir.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(&open, plans).unwrap();

        std::fs::create_dir_all(&request.project).unwrap();
        if let PlanResolution::Resolved(plan) = resolve(&request, &request.project) {
            assert_eq!(
                plan.executable.file_name().unwrap(),
                "Blender",
                "the swapped plan was launched"
            );
        }
    }
}
