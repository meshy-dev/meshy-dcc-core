//! Import jobs: a bounded in-memory store, and the background work of each
//! job (launch, wait for the declaration, download, import, resolve).
//!
//! Every state change happens under the store's lock, so a request ID maps to
//! one job however many requests carry it, and one resolution resumes a job
//! however many arrive at once. Staged files are removed when a job ends,
//! except after `outcome_unknown`: the connector may still be reading them,
//! so they stay an hour.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;

use meshy_dcc_cloud::asset::{AssetFetchError, AssetFetcher, STAGING_MARKER, StagedAsset};
use meshy_dcc_cloud::redeem::{
    MAX_REDEEM_FORMATS, RedeemAnswer, RedeemFailure, RedeemedAsset, TicketRedeemer,
};
use meshy_dcc_cloud::textures::meshy_texture_channels;

use super::catalog::install_command;
use super::executor::{ImportOutcome, execute_import};
use super::host::{HostError, ImportHost};
use super::scrub::scrub_message;
use super::targets::{
    Declaration, build_target, in_declaration_grace, per_project, read_declaration,
};
use super::types::{
    AssetSource, ConflictPolicy, ImportAcceptedResponse, ImportContract, ImportTarget,
    ImportTicket, JobStatus, JobStatusResponse, UnsupportedReason, ValidatedImportRequest,
    retryable_code,
};

/// Most jobs kept in memory.
const MAX_JOBS: usize = 256;

/// How long a finished job is kept (and found again by its request ID).
pub(crate) const JOB_RETENTION: Duration = Duration::from_secs(3600);

/// How long staged files of an `outcome_unknown` job are kept.
pub(crate) const UNKNOWN_OUTCOME_STAGING: Duration = Duration::from_secs(3600);

/// How long a job waits for the user to resolve `needs_action`.
pub(crate) const ACTION_TIMEOUT: Duration = Duration::from_secs(600);

/// How long starting a host and waiting for it to be ready may take.
pub(crate) const LAUNCH_START_TIMEOUT: Duration = Duration::from_secs(90);

/// How long a started host may take to connect and declare its import.
pub(crate) const LAUNCH_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(90);

/// How often a job looks for an instance or its declaration.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// How long redeeming the ticket and downloading the asset may take
/// together, retries included. Meshy preparing the file does not count.
pub(crate) const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// How long Meshy may prepare a ticket's file, from its first `preparing`
/// answer.
pub(crate) const PREPARE_TIMEOUT: Duration = Duration::from_secs(600);

/// The waits before trying a temporary redeem or download failure again: a
/// job tries twice more, the redeem and the download together.
const RETRY_WAITS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

/// What makes two requests with one request ID the same request: the
/// target, and the source (a URL with its format, or the ticket's SHA-256,
/// never the ticket).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Fingerprint {
    dcc_type: String,
    instance_id: Option<String>,
    source: AssetSource,
}

impl Fingerprint {
    pub(crate) fn of(request: &ValidatedImportRequest) -> Self {
        Self {
            dcc_type: request.dcc_type.clone(),
            instance_id: request.instance_id.clone(),
            source: request.source.clone(),
        }
    }
}

impl std::fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fingerprint")
            .field("dcc_type", &self.dcc_type)
            .field("instance_id", &self.instance_id)
            .field("source", &self.source)
            .finish()
    }
}

/// One tracked import job.
#[derive(Debug, Clone)]
pub(crate) struct JobRecord {
    pub job_id: String,
    pub request_id: String,
    pub status: JobStatus,
    pub stage: String,
    pub code: Option<String>,
    pub message: Option<String>,
    pub details: Option<Value>,
    pub readback: Option<Value>,
    pub instance_id: Option<String>,
    /// The format downloaded and imported, once the job knows it.
    pub format: Option<String>,
    /// Whether the file carries animation, once the job knows it.
    pub animation: Option<bool>,
    /// The formats every redeem of this job sends: the target's declaration
    /// when the job first redeems. A later redeem of the job reuses them,
    /// whatever the target declares by then.
    pub redeem_formats: Option<Vec<String>>,
    pub retryable: Option<bool>,
    pub command: Option<String>,
    pub supported_formats: Option<Vec<String>>,
    pub available_formats: Option<Vec<String>>,
    pub created_at: Instant,
    pub finished_at: Option<Instant>,
    /// When a `needs_action` job expires.
    pub action_deadline: Option<Instant>,
    pub target: Option<ImportTarget>,
    pub request: ValidatedImportRequest,
    pub staged: Option<StagedAsset>,
    fingerprint: Fingerprint,
}

impl JobRecord {
    pub(crate) fn running(request: &ValidatedImportRequest, stage: &str) -> Self {
        Self {
            job_id: format!("job-{}", Uuid::new_v4().simple()),
            request_id: request.request_id.clone(),
            status: JobStatus::Running,
            stage: stage.to_string(),
            code: None,
            message: None,
            details: None,
            readback: None,
            instance_id: None,
            format: None,
            animation: None,
            redeem_formats: None,
            retryable: None,
            command: None,
            supported_formats: None,
            available_formats: None,
            created_at: Instant::now(),
            finished_at: None,
            action_deadline: None,
            target: None,
            request: request.clone(),
            staged: None,
            fingerprint: Fingerprint::of(request),
        }
    }

    #[must_use]
    pub(crate) fn to_response(&self) -> JobStatusResponse {
        let end = self.finished_at.unwrap_or_else(Instant::now);
        JobStatusResponse {
            job_id: self.job_id.clone(),
            request_id: self.request_id.clone(),
            status: self.status,
            stage: self.stage.clone(),
            duration_ms: millis(end.saturating_duration_since(self.created_at)),
            instance_id: self.instance_id.clone(),
            format: self.format.clone(),
            code: self.code.clone(),
            message: self.message.clone(),
            retryable: self.retryable,
            details: self.details.clone(),
            readback: self.readback.clone(),
            command: self.command.clone(),
            supported_formats: self.supported_formats.clone(),
            available_formats: self.available_formats.clone(),
        }
    }

    #[must_use]
    pub(crate) fn accepted(&self) -> ImportAcceptedResponse {
        ImportAcceptedResponse {
            job_id: self.job_id.clone(),
            request_id: self.request_id.clone(),
            status: self.status,
            stage: self.stage.clone(),
        }
    }

    fn unfinished(&self) -> bool {
        matches!(self.status, JobStatus::Running | JobStatus::NeedsAction)
    }

    /// End the job with an error. Returns the staged directory to remove now.
    fn fail(&mut self, failure: JobFailure) -> Option<PathBuf> {
        self.status = JobStatus::Error;
        self.retryable = Some(
            failure
                .retryable
                .unwrap_or_else(|| retryable_code(&failure.code)),
        );
        self.code = Some(failure.code);
        self.message = Some(scrub_message(&failure.message));
        self.details = failure.details.map(|details| *details);
        self.readback = None;
        self.command = failure.command;
        self.supported_formats = failure.supported_formats;
        self.available_formats = failure.available_formats;
        if let Some(stage) = failure.stage {
            self.stage = stage.to_string();
        }
        self.finish()
    }

    /// Mark the job ended. Returns its staged directory when it is to be
    /// removed now.
    fn finish(&mut self) -> Option<PathBuf> {
        self.finished_at = Some(Instant::now());
        self.action_deadline = None;
        // An ended job never redeems its ticket.
        if let AssetSource::Ticket(ticket) = &self.request.source {
            drop(ticket.take());
        }
        if self.code.as_deref() == Some("outcome_unknown") {
            return None;
        }
        self.staged.take().map(|staged| staged.staging_dir)
    }
}

/// The time limits of redeeming a ticket and downloading its file: five
/// minutes for both together, retries and their waits included, and ten
/// minutes of Meshy preparing the file, counted from its first `preparing`
/// answer. The five minutes stop while Meshy prepares.
struct TicketClock {
    /// When the five minutes run out; each spell of preparing moves it on.
    download_deadline: Instant,
    /// When preparing runs out, once Meshy first said it is preparing.
    prepare_deadline: Option<Instant>,
    /// When the current spell of preparing began.
    preparing_since: Option<Instant>,
}

impl TicketClock {
    fn new(now: Instant) -> Self {
        Self {
            download_deadline: now + DOWNLOAD_TIMEOUT,
            prepare_deadline: None,
            preparing_since: None,
        }
    }

    /// When the current stage runs out of time.
    fn deadline(&self) -> Instant {
        self.preparing_since
            .and(self.prepare_deadline)
            .unwrap_or(self.download_deadline)
    }

    /// Meshy answered `preparing` at `now`. Returns whether that starts a
    /// spell of preparing.
    fn preparing(&mut self, now: Instant) -> bool {
        self.prepare_deadline.get_or_insert(now + PREPARE_TIMEOUT);
        if self.preparing_since.is_some() {
            return false;
        }
        self.preparing_since = Some(now);
        true
    }

    /// Meshy handed over the file at `now`: the five minutes run on.
    fn ready(&mut self, now: Instant) {
        if let Some(since) = self.preparing_since.take() {
            self.download_deadline += now.saturating_duration_since(since);
        }
    }

    /// How the job ends when the current stage runs out of time in `step`.
    fn timed_out(&self, step: &str) -> JobFailure {
        if self.preparing_since.is_none() {
            return download_timed_out(step);
        }
        JobFailure::new(
            "download_failed",
            format!(
                "Meshy did not prepare the file within {} minutes",
                PREPARE_TIMEOUT.as_secs() / 60
            ),
        )
        .download_step("redeem")
    }
}

/// Sleep `wait`, unless `deadline` comes first. Returns whether the wait
/// ended before the deadline.
async fn sleep_within(deadline: Instant, wait: Duration) -> bool {
    tokio::time::timeout_at(deadline, tokio::time::sleep(wait))
        .await
        .is_ok()
}

/// How a failed download ends the job.
fn fetch_failure(error: &AssetFetchError) -> JobFailure {
    let mut failure = JobFailure::new(error.error_code(), error.to_string())
        .download_step("fetch")
        .at("downloading");
    failure.retryable = Some(error.is_retryable());
    failure
}

/// The redeem and download ran out of time in `step`.
fn download_timed_out(step: &str) -> JobFailure {
    JobFailure::new(
        "download_failed",
        format!(
            "the download did not finish within {} seconds",
            DOWNLOAD_TIMEOUT.as_secs()
        ),
    )
    .download_step(step)
    .at("downloading")
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// How a job ends with an error.
#[derive(Debug, Clone)]
pub(crate) struct JobFailure {
    pub code: String,
    pub message: String,
    pub retryable: Option<bool>,
    pub stage: Option<&'static str>,
    pub command: Option<String>,
    pub supported_formats: Option<Vec<String>>,
    pub available_formats: Option<Vec<String>>,
    /// Boxed: rarely set, and it keeps every `Result<_, JobFailure>` small.
    pub details: Option<Box<Value>>,
}

impl JobFailure {
    pub(crate) fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            retryable: None,
            stage: None,
            command: None,
            supported_formats: None,
            available_formats: None,
            details: None,
        }
    }

    /// How a failed redeem ends the job. `formats` are those it sent.
    fn redeem(failure: RedeemFailure, formats: &[String]) -> Self {
        let mut job_failure = Self::new(failure.code(), failure.message()).download_step("redeem");
        job_failure.retryable = Some(failure.retryable());
        match failure {
            RedeemFailure::NoCommonFormat { available_formats } => {
                job_failure.supported_formats = Some(formats.to_vec());
                job_failure.available_formats = available_formats;
            }
            RedeemFailure::DownloadNotAllowed {
                reason,
                retry_after_ms,
            } => {
                let mut details = serde_json::json!({ "reason": reason.as_str() });
                if let Some(ms) = retry_after_ms {
                    details["retry_after_ms"] = ms.into();
                }
                job_failure.details = Some(Box::new(details));
            }
            _ => {}
        }
        job_failure
    }

    /// A download failure in `step` (`redeem` or `fetch`), which the job
    /// reports as `details.stage`.
    fn download_step(mut self, step: &str) -> Self {
        if self.code == "download_failed" {
            self.details = Some(Box::new(serde_json::json!({ "stage": step })));
        }
        self
    }

    fn at(mut self, stage: &'static str) -> Self {
        self.stage = Some(stage);
        self
    }
}

/// Outcome of offering a new job for a request ID.
pub(crate) enum Admission {
    /// The job is new; start its work.
    Inserted(JobRecord),
    /// A job for this request already exists.
    Existing(JobRecord),
    /// The request ID belongs to a different request.
    Conflict,
}

/// Outcome of a resolution.
pub(crate) enum Resolution {
    /// Resume the import with the staged files.
    Resume {
        record: JobRecord,
        target: ImportTarget,
        staged: StagedAsset,
    },
    /// The job was cancelled; its response.
    Cancelled(JobStatusResponse),
}

/// Why a resolution was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolveRefusal {
    NotFound,
    NotAwaitingAction,
    PolicyNotAllowed,
    StagedAssetUnavailable,
}

#[derive(Default)]
pub(crate) struct Jobs {
    jobs: HashMap<String, JobRecord>,
    by_request: HashMap<String, String>,
}

impl Jobs {
    /// End every `needs_action` job past its deadline. Returns staged
    /// directories to remove.
    fn expire(&mut self, now: Instant) -> Vec<PathBuf> {
        let mut removed = Vec::new();
        for job in self.jobs.values_mut() {
            if job.status == JobStatus::NeedsAction
                && job.action_deadline.is_some_and(|deadline| deadline <= now)
            {
                removed.extend(
                    job.fail(
                        JobFailure::new(
                            "action_expired",
                            "No choice was made within 10 minutes; send the asset again",
                        )
                        .at("awaiting_resolution"),
                    ),
                );
            }
        }
        removed
    }

    /// Drop finished jobs past their retention, then the oldest finished jobs
    /// over the limit. Returns staged directories to remove.
    fn prune(&mut self, now: Instant) -> Vec<PathBuf> {
        let mut removed = Vec::new();
        let expired: Vec<String> = self
            .jobs
            .values()
            .filter(|job| {
                job.finished_at.is_some_and(|finished| {
                    now.saturating_duration_since(finished) >= JOB_RETENTION
                })
            })
            .map(|job| job.job_id.clone())
            .collect();
        for job_id in expired {
            removed.extend(self.remove(&job_id, now));
        }
        if self.jobs.len() > MAX_JOBS {
            let mut finished: Vec<(Instant, String)> = self
                .jobs
                .values()
                .filter_map(|job| job.finished_at.map(|at| (at, job.job_id.clone())))
                .collect();
            finished.sort();
            let excess = self.jobs.len() - MAX_JOBS;
            for (_, job_id) in finished.into_iter().take(excess) {
                removed.extend(self.remove(&job_id, now));
            }
        }
        removed
    }

    /// Forget a job. Returns its staged directory to remove now, unless the
    /// job ended with an unknown outcome less than
    /// [`UNKNOWN_OUTCOME_STAGING`] ago: the connector may still be reading
    /// those files, and the staging sweep removes them later.
    fn remove(&mut self, job_id: &str, now: Instant) -> Option<PathBuf> {
        let job = self.jobs.remove(job_id)?;
        if self.by_request.get(&job.request_id) == Some(&job.job_id) {
            self.by_request.remove(&job.request_id);
        }
        let in_use = job.code.as_deref() == Some("outcome_unknown")
            && job.finished_at.is_some_and(|finished| {
                now.saturating_duration_since(finished) < UNKNOWN_OUTCOME_STAGING
            });
        job.staged
            .filter(|_| !in_use)
            .map(|staged| staged.staging_dir)
    }

    fn tidy(&mut self) -> Vec<PathBuf> {
        let now = Instant::now();
        let mut removed = self.expire(now);
        removed.extend(self.prune(now));
        removed
    }
}

/// The jobs of one import service. Clones share the same jobs.
#[derive(Clone, Default)]
pub(crate) struct ImportJobStore {
    inner: Arc<Mutex<Jobs>>,
}

impl ImportJobStore {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Run `f` on the jobs after expiring and pruning them, then remove the
    /// staged directories that were let go.
    fn with<R>(&self, f: impl FnOnce(&mut Jobs, &mut Vec<PathBuf>) -> R) -> R {
        let mut removed = Vec::new();
        let result = {
            let mut jobs = self.inner.lock();
            removed.extend(jobs.tidy());
            f(&mut jobs, &mut removed)
        };
        remove_dirs(&removed);
        result
    }

    /// The job of `request_id`, if any.
    pub(crate) fn by_request(&self, request_id: &str) -> Option<JobRecord> {
        self.with(|jobs, _| {
            let job_id = jobs.by_request.get(request_id)?;
            jobs.jobs.get(job_id).cloned()
        })
    }

    /// Whether `record`'s request ID already names a different request.
    pub(crate) fn conflicts(record: &JobRecord, existing: &JobRecord) -> bool {
        record.fingerprint != existing.fingerprint
    }

    /// Add `record` unless its request ID already has a job.
    pub(crate) fn admit(&self, record: JobRecord) -> Admission {
        self.with(|jobs, removed| {
            if let Some(existing) = jobs
                .by_request
                .get(&record.request_id)
                .and_then(|job_id| jobs.jobs.get(job_id))
            {
                return if Self::conflicts(&record, existing) {
                    Admission::Conflict
                } else {
                    Admission::Existing(existing.clone())
                };
            }
            jobs.by_request
                .insert(record.request_id.clone(), record.job_id.clone());
            jobs.jobs.insert(record.job_id.clone(), record.clone());
            removed.extend(jobs.prune(Instant::now()));
            Admission::Inserted(record)
        })
    }

    #[must_use]
    pub(crate) fn get(&self, job_id: &str) -> Option<JobRecord> {
        self.with(|jobs, _| jobs.jobs.get(job_id).cloned())
    }

    /// Whether any job is still running or waiting for the user.
    #[must_use]
    pub(crate) fn has_unfinished(&self) -> bool {
        self.with(|jobs, _| jobs.jobs.values().any(JobRecord::unfinished))
    }

    /// Change a running job. Does nothing to a job that has ended.
    pub(crate) fn update(&self, job_id: &str, f: impl FnOnce(&mut JobRecord)) {
        self.with(|jobs, _| {
            if let Some(job) = jobs.jobs.get_mut(job_id).filter(|job| job.unfinished()) {
                f(job);
            }
        });
    }

    /// End a running job with `failure`.
    pub(crate) fn fail(&self, job_id: &str, failure: JobFailure) {
        self.with(|jobs, removed| {
            if let Some(job) = jobs
                .jobs
                .get_mut(job_id)
                .filter(|job| job.status == JobStatus::Running)
            {
                removed.extend(job.fail(failure));
            }
        });
    }

    /// The formats every redeem of running job `job_id` sends: `declared` (at
    /// most [`MAX_REDEEM_FORMATS`] of them) the first time, the same list
    /// from then on.
    pub(crate) fn redeem_formats(&self, job_id: &str, declared: &[String]) -> Vec<String> {
        let first = || declared.iter().take(MAX_REDEEM_FORMATS).cloned().collect();
        self.with(|jobs, _| match jobs.jobs.get_mut(job_id) {
            Some(job) if job.unfinished() => job.redeem_formats.get_or_insert_with(first).clone(),
            _ => first(),
        })
    }

    /// Record the outcome of an import call on a running job.
    fn apply(&self, job_id: &str, outcome: ImportOutcome) -> Option<Instant> {
        self.with(|jobs, removed| {
            let job = jobs
                .jobs
                .get_mut(job_id)
                .filter(|job| job.status == JobStatus::Running)?;
            match outcome {
                ImportOutcome::Ok { readback, message } => {
                    job.status = JobStatus::Ok;
                    job.stage = "completed".to_string();
                    job.code = None;
                    job.message = message.map(|m| scrub_message(&m));
                    job.details = None;
                    job.readback = Some(readback);
                    job.retryable = None;
                    removed.extend(job.finish());
                    None
                }
                ImportOutcome::NeedsAction {
                    code,
                    message,
                    details,
                } => {
                    let deadline = Instant::now() + ACTION_TIMEOUT;
                    job.status = JobStatus::NeedsAction;
                    job.stage = "awaiting_resolution".to_string();
                    job.code = Some(code);
                    job.message = Some(scrub_message(&message));
                    job.details = Some(details);
                    job.retryable = None;
                    job.action_deadline = Some(deadline);
                    Some(deadline)
                }
                ImportOutcome::Error { code, message } => {
                    removed.extend(job.fail(JobFailure::new(&code, message).at("importing")));
                    None
                }
            }
        })
    }

    /// Resolve a `needs_action` job with `policy`, atomically: of several
    /// resolutions, one wins and the others find the job no longer waiting.
    pub(crate) fn resolve(
        &self,
        job_id: &str,
        policy: ConflictPolicy,
        cancel: bool,
    ) -> Result<Resolution, ResolveRefusal> {
        self.with(|jobs, removed| {
            let job = jobs.jobs.get_mut(job_id).ok_or(ResolveRefusal::NotFound)?;
            if job.status != JobStatus::NeedsAction {
                return Err(ResolveRefusal::NotAwaitingAction);
            }
            if cancel {
                removed.extend(job.fail(
                    JobFailure::new("cancelled", "Cancelled by the user").at("awaiting_resolution"),
                ));
                return Ok(Resolution::Cancelled(job.to_response()));
            }
            let details = job.details.clone().unwrap_or(Value::Null);
            let allowed = details
                .get("allowed_policies")
                .and_then(Value::as_array)
                .is_some_and(|list| list.iter().any(|p| p.as_str() == Some(policy.as_str())));
            let dirty = details.get("dirty").and_then(Value::as_bool) == Some(true);
            if !allowed || (dirty && policy == ConflictPolicy::CloseAndNew) {
                return Err(ResolveRefusal::PolicyNotAllowed);
            }
            let (Some(target), Some(staged)) = (job.target.clone(), job.staged.clone()) else {
                return Err(ResolveRefusal::StagedAssetUnavailable);
            };
            if !staged.primary_file.is_file() {
                return Err(ResolveRefusal::StagedAssetUnavailable);
            }
            job.status = JobStatus::Running;
            job.stage = "importing".to_string();
            job.code = None;
            job.message = None;
            job.details = None;
            job.retryable = None;
            job.action_deadline = None;
            job.request.conflict_policy = policy;
            Ok(Resolution::Resume {
                record: job.clone(),
                target,
                staged,
            })
        })
    }

    /// Forget an `outcome_unknown` job's staged files and remove them.
    fn release_staging(&self, job_id: &str) {
        self.with(|jobs, removed| {
            if let Some(job) = jobs.jobs.get_mut(job_id)
                && job.finished_at.is_some()
            {
                removed.extend(job.staged.take().map(|staged| staged.staging_dir));
            }
        });
    }

    /// Staged directories this store still refers to.
    pub(crate) fn staged_dirs(&self) -> Vec<PathBuf> {
        self.with(|jobs, _| {
            jobs.jobs
                .values()
                .filter_map(|job| job.staged.as_ref().map(|s| s.staging_dir.clone()))
                .collect()
        })
    }

    pub(crate) fn downgrade(&self) -> Weak<Mutex<Jobs>> {
        Arc::downgrade(&self.inner)
    }

    pub(crate) fn upgrade(weak: &Weak<Mutex<Jobs>>) -> Option<Self> {
        weak.upgrade().map(|inner| Self { inner })
    }
}

fn remove_dirs(dirs: &[PathBuf]) {
    for dir in dirs {
        if let Err(error) = std::fs::remove_dir_all(dir)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(error = %error, "could not remove staged import files");
        }
    }
}

/// Shared launches: concurrent jobs that start the same host share one start.
pub(crate) type LaunchResult = Result<Option<String>, HostError>;
type LaunchCell = Arc<tokio::sync::OnceCell<LaunchResult>>;

#[derive(Clone, Default)]
pub(crate) struct Launches {
    inner: Arc<Mutex<HashMap<String, LaunchCell>>>,
}

impl Launches {
    /// The start of `dcc_type` under way, or a new one. A job takes it when
    /// it is admitted, so jobs admitted while a start runs share that start
    /// even when their work begins after it ended.
    fn join(&self, dcc_type: &str) -> LaunchCell {
        self.inner
            .lock()
            .entry(dcc_type.to_string())
            .or_default()
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn shares_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Run the start `cell` stands for through `host`, once.
    async fn launch(
        &self,
        cell: LaunchCell,
        host: &dyn ImportHost,
        dcc_type: &str,
    ) -> LaunchResult {
        let result = cell
            .get_or_init(|| async {
                match tokio::time::timeout(LAUNCH_START_TIMEOUT, host.launch_host(dcc_type)).await {
                    Ok(result) => result,
                    Err(_) => Err(HostError::new(
                        "launch_timeout",
                        format!("{dcc_type} did not start within {LAUNCH_START_TIMEOUT:?}"),
                        false,
                    )),
                }
            })
            .await
            .clone();
        let mut map = self.inner.lock();
        if map
            .get(dcc_type)
            .is_some_and(|current| Arc::ptr_eq(current, &cell))
        {
            map.remove(dcc_type);
        }
        result
    }
}

/// What a job's background work needs.
#[derive(Clone)]
pub(crate) struct JobContext {
    pub jobs: ImportJobStore,
    pub fetcher: AssetFetcher,
    pub host: Arc<dyn ImportHost>,
    pub launches: Launches,
    pub redeemer: Option<Arc<dyn TicketRedeemer>>,
}

impl JobContext {
    /// Import into `target`, a live instance picked by the request. A target
    /// that has not declared yet is waited for first.
    pub(crate) fn spawn_import(&self, job_id: String, target: ImportTarget) {
        let ctx = self.clone();
        tokio::spawn(async move {
            let Some(job) = ctx.jobs.get(&job_id) else {
                return;
            };
            let target = if target.awaiting_declaration {
                match ctx
                    .await_declaration(&job_id, &job.request, &target.instance_id, true)
                    .await
                {
                    Some(target) => target,
                    None => return,
                }
            } else {
                target
            };
            ctx.download_and_import(&job_id, job.request, target).await;
        });
    }

    /// Start the host, wait for the instance it started to connect and
    /// declare, then import into that instance only.
    pub(crate) fn spawn_auto_launch(&self, job_id: String) {
        let Some(job) = self.jobs.get(&job_id) else {
            return;
        };
        let request = job.request;
        let launch = self.launches.join(&request.dcc_type);
        let ctx = self.clone();
        tokio::spawn(async move {
            let instance_id = match ctx
                .launches
                .launch(launch, ctx.host.as_ref(), &request.dcc_type)
                .await
            {
                Ok(Some(instance_id)) => instance_id,
                Ok(None) => {
                    ctx.jobs.fail(
                        &job_id,
                        JobFailure::new(
                            "launch_failed",
                            format!(
                                "{} started but did not report its instance; open it and send again",
                                request.dcc_type
                            ),
                        )
                        .at("launching_host"),
                    );
                    return;
                }
                Err(error) => {
                    let code = if error.code == "launch_timeout" {
                        "launch_timeout"
                    } else {
                        "launch_failed"
                    };
                    ctx.jobs.fail(
                        &job_id,
                        JobFailure::new(code, error.message).at("launching_host"),
                    );
                    return;
                }
            };
            ctx.jobs.update(&job_id, |job| {
                job.instance_id = Some(instance_id.clone());
            });
            let Some(target) = ctx
                .await_declaration(&job_id, &request, &instance_id, false)
                .await
            else {
                return;
            };
            ctx.download_and_import(&job_id, request, target).await;
        });
    }

    /// Wait (in the `launching_host` stage) until the instance `instance_id`
    /// is live and has declared, then check the request against the
    /// declaration. Ends the job and returns `None` when it cannot import.
    /// `live` says the instance was already live, so its closing ends the
    /// wait at once.
    async fn await_declaration(
        &self,
        job_id: &str,
        request: &ValidatedImportRequest,
        instance_id: &str,
        live: bool,
    ) -> Option<ImportTarget> {
        let fail = |failure: JobFailure| {
            self.jobs.fail(job_id, failure.at("launching_host"));
            None
        };
        let Ok(uuid) = Uuid::parse_str(instance_id) else {
            return fail(JobFailure::new(
                "launch_failed",
                "the started host reported an invalid instance ID",
            ));
        };
        // The job names the instance it waits for, and fails with it.
        self.jobs.update(job_id, |job| {
            job.instance_id = Some(uuid.to_string());
        });
        let deadline = Instant::now() + LAUNCH_REGISTRATION_TIMEOUT;
        let mut seen = live;
        loop {
            let live = self.host.live_instances().await;
            if let Some(entry) = live.iter().find(|entry| entry.instance_id == uuid) {
                seen = true;
                let now = SystemTime::now();
                match read_declaration(entry) {
                    Declaration::Missing if in_declaration_grace(entry, now) => {}
                    _ => {
                        let target = build_target(self.host.as_ref(), entry, now);
                        if let Err(failure) = check_request(self.host.as_ref(), &target, request) {
                            return fail(failure);
                        }
                        self.jobs.update(job_id, |job| {
                            job.instance_id = Some(target.instance_id.clone());
                            job.target = Some(target.clone());
                        });
                        return Some(target);
                    }
                }
            } else if seen {
                return fail(JobFailure::new(
                    "instance_offline",
                    format!("the {} instance closed before the import", request.dcc_type),
                ));
            }
            if Instant::now() >= deadline {
                return fail(JobFailure::new(
                    "launch_timeout",
                    format!(
                        "{} did not connect within {LAUNCH_REGISTRATION_TIMEOUT:?}",
                        request.dcc_type
                    ),
                ));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn download_and_import(
        &self,
        job_id: &str,
        request: ValidatedImportRequest,
        target: ImportTarget,
    ) {
        let Some(contract) = target.import_contract.clone() else {
            self.jobs.fail(
                job_id,
                JobFailure::new("internal_error", "the target has no import contract"),
            );
            return;
        };
        self.jobs.update(job_id, |job| {
            job.stage = "downloading".to_string();
            job.instance_id = Some(target.instance_id.clone());
            job.target = Some(target.clone());
        });
        let downloaded = match &request.source {
            AssetSource::Url { url, format } => {
                self.jobs.update(job_id, |job| {
                    job.format = Some(format.clone());
                    job.animation = request.animation;
                });
                let deadline = Instant::now() + DOWNLOAD_TIMEOUT;
                let fetch = self.fetch(url, format, &request, &contract);
                match tokio::time::timeout_at(deadline, fetch).await {
                    Ok(Ok(staged)) => Ok((staged, request.animation)),
                    Ok(Err(error)) => Err(fetch_failure(&error)),
                    Err(_) => Err(download_timed_out("fetch")),
                }
            }
            AssetSource::Ticket(ticket) => {
                let downloaded = self
                    .download_ticket(job_id, ticket, &request, &target, &contract)
                    .await;
                // The job is done with its ticket.
                drop(ticket.take());
                downloaded.map(|(staged, animation)| (staged, Some(animation)))
            }
        };
        let (staged, animation) = match downloaded {
            Ok(downloaded) => downloaded,
            Err(failure) => {
                self.jobs.fail(job_id, failure);
                return;
            }
        };
        let mut kept = false;
        self.jobs.update(job_id, |job| {
            job.stage = "importing".to_string();
            job.staged = Some(staged.clone());
            kept = true;
        });
        if !kept {
            remove_dirs(&[staged.staging_dir]);
            return;
        }
        self.import(job_id, &target, &request, &staged, animation)
            .await;
    }

    /// Download and stage `url` in `format` for `request`.
    async fn fetch(
        &self,
        url: &str,
        format: &str,
        request: &ValidatedImportRequest,
        contract: &ImportContract,
    ) -> Result<StagedAsset, AssetFetchError> {
        self.fetcher
            .fetch_and_stage(
                url,
                &request.request_id,
                format,
                request.name.as_deref(),
                Some(contract.max_file_size_mb),
            )
            .await
    }

    /// Redeem the ticket and download its file. While Meshy prepares the
    /// file the job is in the `preparing` stage and asks again after the
    /// wait Meshy names. A temporary failure of the redeem or the download
    /// is tried again, up to [`RETRY_WAITS`] more times in all; every redeem
    /// sends the same ticket and formats. [`TicketClock`] keeps the time
    /// limits. Returns the staged files and whether they carry animation.
    async fn download_ticket(
        &self,
        job_id: &str,
        ticket: &ImportTicket,
        request: &ValidatedImportRequest,
        target: &ImportTarget,
        contract: &ImportContract,
    ) -> Result<(StagedAsset, bool), JobFailure> {
        let Some(redeemer) = self.redeemer.as_ref() else {
            return Err(JobFailure::new(
                "account_not_linked",
                "Meshy DCC is not connected to a Meshy account",
            ));
        };
        let formats = self.jobs.redeem_formats(job_id, &contract.formats);
        let mut clock = TicketClock::new(Instant::now());
        let mut retry_waits = RETRY_WAITS.into_iter();
        let mut redeemed: Option<RedeemedAsset> = None;
        loop {
            let (failure, retry_after) = match &redeemed {
                None => {
                    // An ended job holds no ticket: it asks nothing more.
                    // Asking again with the same ticket is safe: Meshy
                    // charges a ticket once, when it first hands over the
                    // file.
                    let Some(raw) = ticket.peek() else {
                        return Err(JobFailure::new(
                            "internal_error",
                            "the import ticket was already used",
                        ));
                    };
                    let answer =
                        tokio::time::timeout_at(clock.deadline(), redeemer.redeem(&raw, &formats))
                            .await;
                    drop(raw);
                    match answer {
                        Err(_) => return Err(clock.timed_out("redeem")),
                        Ok(Ok(RedeemAnswer::Preparing { retry_after })) => {
                            if clock.preparing(Instant::now()) {
                                self.jobs.update(job_id, |job| {
                                    job.stage = "preparing".to_string();
                                });
                            }
                            if !sleep_within(clock.deadline(), retry_after).await {
                                return Err(clock.timed_out("redeem"));
                            }
                            continue;
                        }
                        Ok(Ok(RedeemAnswer::Ready(asset))) => {
                            clock.ready(Instant::now());
                            drop(ticket.take());
                            self.jobs.update(job_id, |job| {
                                job.stage = "downloading".to_string();
                            });
                            let asset = redeemed_for(asset, &formats, target, contract)?;
                            self.jobs.update(job_id, |job| {
                                job.format = Some(asset.format.clone());
                                job.animation = Some(asset.animation);
                            });
                            redeemed = Some(asset);
                            continue;
                        }
                        Ok(Err(failure)) if failure.is_temporary() => {
                            let retry_after = failure.retry_after();
                            (JobFailure::redeem(failure, &formats), retry_after)
                        }
                        Ok(Err(failure)) => return Err(JobFailure::redeem(failure, &formats)),
                    }
                }
                Some(asset) => {
                    let fetch = self.fetch(&asset.url, &asset.format, request, contract);
                    match tokio::time::timeout_at(clock.deadline(), fetch).await {
                        Ok(Ok(staged)) => return Ok((staged, asset.animation)),
                        // The network, or a CDN server error.
                        Ok(Err(error)) if error.is_transient() => (fetch_failure(&error), None),
                        // The CDN or the download rules refused the file.
                        Ok(Err(error)) => return Err(fetch_failure(&error)),
                        Err(_) => return Err(clock.timed_out("fetch")),
                    }
                }
            };
            let Some(wait) = retry_waits.next() else {
                return Err(failure);
            };
            tracing::info!(
                step = if redeemed.is_some() { "fetch" } else { "redeem" },
                code = %failure.code,
                "temporary import download failure; trying again"
            );
            // Out of time before trying again: the failure ends the job.
            if !sleep_within(clock.deadline(), retry_after.unwrap_or(wait)).await {
                return Err(failure);
            }
        }
    }

    /// Resume a resolved job with its staged files.
    pub(crate) fn spawn_resume(
        &self,
        job_id: String,
        target: ImportTarget,
        record: JobRecord,
        staged: StagedAsset,
    ) {
        let ctx = self.clone();
        tokio::spawn(async move {
            ctx.import(&job_id, &target, &record.request, &staged, record.animation)
                .await;
        });
    }

    async fn import(
        &self,
        job_id: &str,
        target: &ImportTarget,
        request: &ValidatedImportRequest,
        staged: &StagedAsset,
        animation: Option<bool>,
    ) {
        // Meshy packages name their images by material channel.
        let textures = meshy_texture_channels(&staged.primary_file, &staged.texture_files);
        let outcome = execute_import(
            self.host.as_ref(),
            target,
            request,
            staged,
            &textures,
            animation,
        )
        .await;
        let unknown =
            matches!(&outcome, ImportOutcome::Error { code, .. } if code == "outcome_unknown");
        if let Some(deadline) = self.jobs.apply(job_id, outcome) {
            self.expire_at(deadline);
        }
        if unknown {
            // The staging sweep of every import service sharing the root
            // counts the hour from the marker's change.
            if let Err(error) = std::fs::write(staged.staging_dir.join(STAGING_MARKER), b"") {
                tracing::debug!(error = %error, "could not refresh the staging marker");
            }
            self.release_staging_after(job_id.to_string(), UNKNOWN_OUTCOME_STAGING);
        }
    }

    /// Expire `needs_action` jobs at `deadline`, also when nobody asks.
    fn expire_at(&self, deadline: Instant) {
        let weak = self.jobs.downgrade();
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(jobs) = ImportJobStore::upgrade(&weak) {
                // Reading the store expires what is due.
                let _ = jobs.has_unfinished();
            }
        });
    }

    fn release_staging_after(&self, job_id: String, after: Duration) {
        let weak = self.jobs.downgrade();
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            if let Some(jobs) = ImportJobStore::upgrade(&weak) {
                jobs.release_staging(&job_id);
            }
        });
    }
}

/// Check `request` against what `target` declared. The failure carries the
/// code, and the command or formats the user needs. A ticket's format and
/// animation are known, and checked, only once it is redeemed.
// Called once per import; a refusal is the job's failure as it is.
#[allow(clippy::result_large_err)]
pub(crate) fn check_request(
    host: &dyn ImportHost,
    target: &ImportTarget,
    request: &ValidatedImportRequest,
) -> Result<(), JobFailure> {
    let Some(contract) = target.import_contract.as_ref() else {
        let reason = target
            .reason
            .unwrap_or(UnsupportedReason::AdapterUpgradeRequired);
        let mut failure = JobFailure::new(reason.as_str(), unsupported_message(target, reason));
        failure.command = reason
            .needs_connector_upgrade()
            .then(|| install_command(&target.dcc_type, per_project(host, &target.dcc_type)));
        return Err(failure);
    };
    let AssetSource::Url { format, .. } = &request.source else {
        return Ok(());
    };
    if !contract.formats.contains(format) {
        let mut failure = JobFailure::new(
            "unsupported_format",
            format!(
                "{} imports {}, not {format}",
                target.display_name,
                contract.formats.join(", "),
            ),
        );
        failure.supported_formats = Some(contract.formats.clone());
        return Err(failure);
    }
    if request.animation == Some(true) && !contract.accepts_animation {
        return Err(animation_not_supported(target));
    }
    Ok(())
}

fn animation_not_supported(target: &ImportTarget) -> JobFailure {
    JobFailure::new(
        "animation_not_supported",
        format!("{} does not import animation", target.display_name),
    )
}

/// Check what a ticket was redeemed for against the request and `target`'s
/// declaration, before anything is downloaded.
// Called once per import; a refusal is the job's failure as it is.
#[allow(clippy::result_large_err)]
fn redeemed_for(
    asset: RedeemedAsset,
    formats: &[String],
    target: &ImportTarget,
    contract: &ImportContract,
) -> Result<RedeemedAsset, JobFailure> {
    if !formats.contains(&asset.format) {
        return Err(JobFailure::new(
            "internal_error",
            "Meshy answered with a format that was not asked for",
        ));
    }
    if asset.animation && !contract.accepts_animation {
        let mut failure = animation_not_supported(target);
        // Sending again once the host is running asks without animation.
        failure.retryable = Some(true);
        return Err(failure);
    }
    Ok(asset)
}

pub(crate) fn unsupported_message(target: &ImportTarget, reason: UnsupportedReason) -> String {
    let name = &target.display_name;
    match reason {
        UnsupportedReason::AdapterUpgradeRequired => format!(
            "the {name} connector does not declare scene import; upgrade it and restart {name}"
        ),
        UnsupportedReason::AdapterCapabilityInvalid => format!(
            "the {name} connector's scene import declaration is invalid; upgrade it and restart {name}"
        ),
        UnsupportedReason::ImportNotSupported => format!("{name} does not import models"),
        UnsupportedReason::CoreUpgradeRequired => {
            format!("the {name} connector is newer than this Meshy DCC; upgrade Meshy DCC")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn request(n: usize) -> ValidatedImportRequest {
        ValidatedImportRequest {
            request_id: format!("req-{n}"),
            dcc_type: "blender".into(),
            instance_id: None,
            source: AssetSource::Url {
                url: "https://assets.meshy.ai/a.glb".into(),
                format: "glb".into(),
            },
            name: None,
            animation: None,
            conflict_policy: ConflictPolicy::Ask,
            auto_launch_confirmed: false,
        }
    }

    fn insert(jobs: &mut Jobs, job: JobRecord) {
        jobs.by_request
            .insert(job.request_id.clone(), job.job_id.clone());
        jobs.jobs.insert(job.job_id.clone(), job);
    }

    fn ended(n: usize, code: &str, staging_dir: Option<&Path>) -> JobRecord {
        let mut job = JobRecord::running(&request(n), "importing");
        job.staged = staging_dir.map(|dir| StagedAsset {
            staging_dir: dir.to_path_buf(),
            primary_file: dir.join("a.glb"),
            texture_dir: None,
            texture_files: Vec::new(),
            sha256: String::new(),
            format: "glb".into(),
            bytes: 0,
            receipt_path: dir.join("handoff-receipt.json"),
        });
        let _ = job.fail(JobFailure::new(code, "ended"));
        job
    }

    /// A job's first redeem fixes the formats every later redeem sends,
    /// whatever the target declares by then; at most 16 go.
    #[test]
    fn a_jobs_redeem_formats_are_those_of_its_first_redeem() {
        let store = ImportJobStore::new();
        let record = JobRecord::running(&request(1), "downloading");
        let job_id = record.job_id.clone();
        assert!(matches!(store.admit(record), Admission::Inserted(_)));
        let declared =
            |formats: &[&str]| -> Vec<String> { formats.iter().map(|f| f.to_string()).collect() };
        assert_eq!(
            store.redeem_formats(&job_id, &declared(&["fbx", "glb"])),
            declared(&["fbx", "glb"])
        );
        assert_eq!(
            store.redeem_formats(&job_id, &declared(&["obj"])),
            declared(&["fbx", "glb"])
        );
        assert_eq!(
            store.get(&job_id).unwrap().redeem_formats,
            Some(declared(&["fbx", "glb"]))
        );

        let many: Vec<String> = (0..20).map(|n| format!("f{n}")).collect();
        let record = JobRecord::running(&request(2), "downloading");
        let other = record.job_id.clone();
        assert!(matches!(store.admit(record), Admission::Inserted(_)));
        assert_eq!(store.redeem_formats(&other, &many), many[..16].to_vec());
    }

    #[test]
    fn jobs_over_the_limit_go_without_the_files_of_a_fresh_unknown_outcome() {
        let staging = tempfile::tempdir().unwrap();
        let mut jobs = Jobs::default();
        insert(&mut jobs, ended(0, "outcome_unknown", Some(staging.path())));
        for n in 1..MAX_JOBS {
            insert(&mut jobs, ended(n, "import_failed", None));
        }
        // At the limit nothing is dropped, also on a read.
        assert!(jobs.prune(Instant::now()).is_empty());
        assert_eq!(jobs.jobs.len(), MAX_JOBS);

        insert(&mut jobs, ended(MAX_JOBS, "import_failed", None));
        let removed = jobs.prune(Instant::now());
        assert_eq!(jobs.jobs.len(), MAX_JOBS);
        assert!(
            !jobs.by_request.contains_key("req-0"),
            "the oldest job is dropped"
        );
        assert!(
            removed.is_empty(),
            "the connector may still read a fresh unknown outcome's files: {removed:?}"
        );
    }
}
