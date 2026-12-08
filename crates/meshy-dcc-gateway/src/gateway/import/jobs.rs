//! Bounded in-memory async job store and execution orchestration for imports.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use serde_json::Value;
use uuid::Uuid;

use meshy_dcc_cloud::asset::{AssetFetcher, StagedAsset};

use super::executor::{ImportOutcome, execute_import};
use super::host::ImportHost;
use super::installed::normalize_dcc;
use super::targets::discover_targets;
use super::types::{
    ConflictPolicy, ImportTarget, JobStatus, JobStatusResponse, ValidatedImportRequest,
};

/// Maximum completed/active jobs retained in memory.
const MAX_JOBS: usize = 256;

/// Completed jobs older than this are pruned when inserting new jobs.
const JOB_RETENTION: Duration = Duration::from_secs(3600);

/// How long an auto-launched host has to connect to the gateway.
const LAUNCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(90);

/// Internal state of one tracked import job.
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
    pub target: Option<ImportTarget>,
    pub request: ValidatedImportRequest,
    pub staged_asset: Option<StagedAsset>,
}

impl JobRecord {
    #[must_use]
    pub fn to_response(&self) -> JobStatusResponse {
        let duration_ms = self
            .duration_ms
            .or_else(|| Some(elapsed_ms(self.created_at)));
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

    fn running(job_id: &str, request: &ValidatedImportRequest, stage: &str) -> Self {
        Self {
            job_id: job_id.to_string(),
            request_id: request.request_id.clone(),
            status: JobStatus::Running,
            stage: Some(stage.to_string()),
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
        }
    }
}

fn elapsed_ms(since: Instant) -> u64 {
    since.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn new_job_id() -> String {
    format!("job-{}", Uuid::new_v4().simple())
}

/// Thread-safe bounded job registry.
#[derive(Clone, Default)]
pub struct ImportJobStore {
    jobs: Arc<RwLock<HashMap<String, JobRecord>>>,
}

impl ImportJobStore {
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

    /// Whether any job is still running or waiting for the user.
    #[must_use]
    pub fn has_unfinished(&self) -> bool {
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
    jobs: ImportJobStore,
    fetcher: AssetFetcher,
    host: Arc<dyn ImportHost>,
    target: ImportTarget,
    request: ValidatedImportRequest,
) -> (String, String) {
    let job_id = new_job_id();
    let initial_stage = "downloading";

    let mut record = JobRecord::running(&job_id, &request, initial_stage);
    record.instance_id = Some(target.instance_id.clone());
    record.target = Some(target.clone());
    jobs.insert(record);

    let spawned_job_id = job_id.clone();
    tokio::spawn(async move {
        let Some(staged) = download(&jobs, &spawned_job_id, &fetcher, &target, &request).await
        else {
            return;
        };
        let outcome = execute_import(host.as_ref(), &target, &request, &staged).await;
        apply_execution_outcome(&jobs, &spawned_job_id, outcome);
    });

    (job_id, initial_stage.to_string())
}

/// Spawn a background job that first auto-launches a global installed host
/// (only after `auto_launch_confirmed == true`) and then downloads and imports.
pub(crate) fn spawn_auto_launch_import_job(
    jobs: ImportJobStore,
    fetcher: AssetFetcher,
    host: Arc<dyn ImportHost>,
    request: ValidatedImportRequest,
) -> (String, String) {
    let job_id = new_job_id();
    let initial_stage = "launching_host".to_string();
    jobs.insert(JobRecord::running(&job_id, &request, &initial_stage));

    let spawned_job_id = job_id.clone();
    tokio::spawn(async move {
        let launched_instance_id = match host.launch_host(&request.dcc_type).await {
            Ok(instance_id) => instance_id,
            Err(err) => {
                fail_launch_job(
                    &jobs,
                    &spawned_job_id,
                    &err.code,
                    err.message,
                    err.retryable,
                );
                return;
            }
        };

        // Wait for the launched host to register with the gateway.
        let deadline = Instant::now() + LAUNCH_CONNECT_TIMEOUT;
        let dcc_key = normalize_dcc(&request.dcc_type);
        let mut target: Option<ImportTarget> = None;
        while Instant::now() < deadline {
            let live = discover_targets(host.as_ref()).await;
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

        let Some(staged) = download(&jobs, &spawned_job_id, &fetcher, &target, &request).await
        else {
            return;
        };
        let outcome = execute_import(host.as_ref(), &target, &request, &staged).await;
        apply_execution_outcome(&jobs, &spawned_job_id, outcome);
    });

    (job_id, initial_stage)
}

/// Resume a `needs_action` job using its already-staged asset (no re-download!).
pub(crate) fn spawn_resolve_job(
    jobs: ImportJobStore,
    host: Arc<dyn ImportHost>,
    job_id: String,
    target: ImportTarget,
    mut request: ValidatedImportRequest,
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

    request.conflict_policy = conflict_policy;
    tokio::spawn(async move {
        let outcome = execute_import(host.as_ref(), &target, &request, &staged_asset).await;
        apply_execution_outcome(&jobs, &job_id, outcome);
    });
}

/// Download and stage the asset for `target`. On failure, record the error on
/// the job and return `None`.
async fn download(
    jobs: &ImportJobStore,
    job_id: &str,
    fetcher: &AssetFetcher,
    target: &ImportTarget,
    request: &ValidatedImportRequest,
) -> Option<StagedAsset> {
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
            jobs.update(job_id, |job| {
                job.stage = Some("importing".to_string());
                job.staged_asset = Some(staged.clone());
            });
            Some(staged)
        }
        Err(err) => {
            jobs.update(job_id, |job| {
                job.status = JobStatus::Error;
                job.stage = Some("downloading".to_string());
                job.code = Some(err.error_code().to_string());
                job.message = Some(err.to_string());
                job.retryable = Some(err.is_retryable());
                job.duration_ms = Some(elapsed_ms(job.created_at));
            });
            None
        }
    }
}

fn apply_execution_outcome(jobs: &ImportJobStore, job_id: &str, outcome: ImportOutcome) {
    jobs.update(job_id, |job| {
        let elapsed = elapsed_ms(job.created_at);
        match outcome {
            ImportOutcome::Ok { readback, message } => {
                job.status = JobStatus::Ok;
                job.stage = Some("completed".to_string());
                job.code = None;
                job.message = message;
                job.details = None;
                job.readback = readback;
                job.retryable = None;
                job.duration_ms = Some(elapsed);
            }
            ImportOutcome::NeedsAction {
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
            ImportOutcome::Error {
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
    jobs: &ImportJobStore,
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
        job.duration_ms = Some(elapsed_ms(job.created_at));
    });
}
