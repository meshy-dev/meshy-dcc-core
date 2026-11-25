//! Bounded in-memory async job store and execution orchestration for `/webapp/v1/import`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use serde_json::Value;
use uuid::Uuid;

use super::asset_fetcher::AssetFetcher;
use super::core_adapter::{CoreAdapterExecutor, launch_plan_file, normalize_dcc};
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
            Some(self.created_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64)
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
    let initial_stage = "launching".to_string();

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
        let plan_path = launch_plan_file(&registry_dir, &request.dcc_type);
        if let Err(err) = launch_from_plan(&plan_path) {
            jobs.update(&spawned_job_id, |job| {
                job.status = JobStatus::Error;
                job.stage = Some("launching".to_string());
                job.code = Some("launch_failed".to_string());
                job.message = Some(err);
                job.retryable = Some(false);
                job.duration_ms = Some(
                    job.created_at
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64,
                );
            });
            return;
        }

        // Wait up to 60 seconds for the launched host to register with the gateway.
        let deadline = Instant::now() + Duration::from_secs(60);
        let dcc_key = normalize_dcc(&request.dcc_type);
        let mut target: Option<WebappTarget> = None;
        while Instant::now() < deadline {
            let live = core_executor
                .discover_targets(&std::collections::HashSet::new())
                .await;
            if let Some(found) = live.into_iter().find(|t| t.dcc_type == dcc_key) {
                target = Some(found);
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        let Some(target) = target else {
            jobs.update(&spawned_job_id, |job| {
                job.status = JobStatus::Error;
                job.stage = Some("launching".to_string());
                job.code = Some("launch_timeout".to_string());
                job.message = Some(format!(
                    "launched {} did not connect to gateway within timeout",
                    request.dcc_type
                ));
                job.retryable = Some(true);
                job.duration_ms = Some(
                    job.created_at
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64,
                );
            });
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

fn apply_execution_outcome(
    jobs: &WebappJobStore,
    job_id: &str,
    outcome: ImportExecutionOutcome,
) {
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

fn launch_from_plan(plan_path: &std::path::Path) -> Result<(), String> {
    let raw = std::fs::read_to_string(plan_path)
        .map_err(|_| "no published launch plan found for this host".to_string())?;
    let doc: Value = serde_json::from_str(&raw)
        .map_err(|err| format!("malformed launch plan: {err}"))?;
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
