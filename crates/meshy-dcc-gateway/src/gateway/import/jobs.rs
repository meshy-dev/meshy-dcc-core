//! Import jobs: a bounded in-memory store, and the background work of each
//! job (launch, wait for the declaration, redeem and download, wait for an
//! account, import, resolve). A ticket job that needs an account first waits
//! for it before it launches anything.
//!
//! Every state change happens under the store's lock, so a request ID maps to
//! one job however many requests carry it, and one resolution resumes a job
//! however many arrive at once. Staged files are removed when a job ends,
//! except after `outcome_unknown`: the connector may still be reading them,
//! so they stay an hour.
//!
//! A job can be cancelled until its import call starts. Cancelling ends it
//! under the lock and stops its background work at its next await: a wait
//! ends, a redeem or download under way is dropped (a download removes what
//! it staged), and a host that is starting keeps starting.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use meshy_dcc_cloud::asset::{AssetFetchError, AssetFetcher, STAGING_MARKER, StagedAsset};
use meshy_dcc_cloud::import_params::{FileContents, PrivateValue};
use meshy_dcc_cloud::redeem::{
    MAX_REDEEM_FORMATS, RedeemAnswer, RedeemFailure, RedeemedAsset, TicketRedeemer,
};
use meshy_dcc_cloud::textures::meshy_texture_channels;
use meshy_dcc_cloud::token_store::SignIn;
use meshy_dcc_models::DccName;

use super::catalog::install_command;
use super::executor::{ImportOutcome, execute_import};
use super::host::{HostError, ImportHost};
use super::installed::dcc_key;
use super::launch::HOST_RESTART_REQUIRED;
use super::scrub::scrub_message;
use super::targets::{Declaration, build_target, per_project, read_declaration};
use super::types::{
    AssetSource, ConflictPolicy, ImportAcceptedResponse, ImportContract, ImportDiagnostics,
    ImportTarget, ImportTicket, JobStatus, JobStatusResponse, UnsupportedReason,
    ValidatedImportRequest, retryable_code,
};

/// Most jobs kept in memory.
const MAX_JOBS: usize = 256;

/// How long a finished job is kept (and found again by its request ID).
pub(crate) const JOB_RETENTION: Duration = Duration::from_secs(3600);

/// How long staged files of an `outcome_unknown` job are kept.
pub(crate) const UNKNOWN_OUTCOME_STAGING: Duration = Duration::from_secs(3600);

/// How long a job waits for the user to resolve `needs_action`.
pub(crate) const ACTION_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) use meshy_dcc_lifecycle::application::scene_import::{
    ACCOUNT_TIMEOUT, DOWNLOAD_TIMEOUT, LAUNCH_REGISTRATION_TIMEOUT, LAUNCH_START_TIMEOUT,
    MissingDeclaration, PREPARE_TIMEOUT,
};

/// How often a job looks for an instance or its declaration.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The waits before trying a temporary redeem or download failure again: a
/// job tries twice more, the redeem and the download together.
const RETRY_WAITS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

/// How often a job waiting for an account reads the credential file. A new
/// sign-in is redeemed within two seconds.
const SIGN_IN_POLL: Duration = Duration::from_millis(500);

/// How long a job that has to start its host waits to learn whether the local
/// sign-in works: renewing an access token that is due takes one request.
/// Past it the host starts, and the redeem finds out.
const SIGN_IN_CHECK_LIMIT: Duration = Duration::from_secs(3);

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
    pub observer: Option<fn(super::ImportEvent<'_>)>,
    pub job_id: String,
    pub request_id: String,
    pub status: JobStatus,
    pub stage: String,
    pub code: Option<String>,
    pub message: Option<String>,
    pub details: Option<Value>,
    pub readback: Option<PrivateValue>,
    pub instance_id: Option<String>,
    /// Why the job waits for an account, while it does.
    pub account_issue: Option<String>,
    /// The format downloaded and imported, once the job knows it.
    pub format: Option<String>,
    /// What the file holds, once the job knows it.
    pub contents: FileContents,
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
    /// The versions of the instance the job waits for, and what went wrong,
    /// as far as the service knows, once the job failed.
    pub diagnostics: ImportDiagnostics,
    pub request: ValidatedImportRequest,
    pub staged: Option<StagedAsset>,
    /// Cancelled when the job is: its background work stops.
    cancelled: CancellationToken,
    fingerprint: Fingerprint,
}

impl JobRecord {
    pub(crate) fn running(request: &ValidatedImportRequest, stage: &str) -> Self {
        Self {
            observer: None,
            job_id: format!("job-{}", Uuid::new_v4().simple()),
            request_id: request.request_id.clone(),
            status: JobStatus::Running,
            stage: stage.to_string(),
            code: None,
            message: None,
            details: None,
            readback: None,
            instance_id: None,
            account_issue: None,
            format: None,
            contents: FileContents::default(),
            redeem_formats: None,
            retryable: None,
            command: None,
            supported_formats: None,
            available_formats: None,
            created_at: Instant::now(),
            finished_at: None,
            action_deadline: None,
            target: None,
            diagnostics: ImportDiagnostics::default(),
            request: request.clone(),
            staged: None,
            cancelled: CancellationToken::new(),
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
            account_issue: self.account_issue.clone(),
            format: self.format.clone(),
            code: self.code.clone(),
            message: self.message.clone(),
            retryable: self.retryable,
            details: self.details.clone(),
            readback: self.readback.clone(),
            command: self.command.clone(),
            supported_formats: self.supported_formats.clone(),
            available_formats: self.available_formats.clone(),
            diagnostics: self.diagnostics(),
        }
    }

    /// The failure's facts and the target's versions, when there are any.
    fn diagnostics(&self) -> Option<ImportDiagnostics> {
        let mut diagnostics = self.diagnostics.clone();
        if let Some(target) = &self.target {
            diagnostics.host_version = target.host_version.clone();
            diagnostics.adapter_version = target.adapter_version.clone();
        }
        (!diagnostics.is_empty()).then_some(diagnostics)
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
        self.account_issue = None;
        self.command = failure.command;
        self.supported_formats = failure.supported_formats;
        self.available_formats = failure.available_formats;
        // The versions the job saw before, unless the failure names newer.
        let mut diagnostics = failure.diagnostics.map(|d| *d).unwrap_or_default();
        diagnostics.host_version = diagnostics
            .host_version
            .or_else(|| self.diagnostics.host_version.take());
        diagnostics.adapter_version = diagnostics
            .adapter_version
            .or_else(|| self.diagnostics.adapter_version.take());
        self.diagnostics = diagnostics;
        if let Some(stage) = failure.stage {
            self.stage = stage.to_string();
        }
        self.finish()
    }

    /// Move the notification out of the store once, even when no client
    /// polls this job. Run observers only after releasing the store lock.
    fn completion(&mut self) -> Option<impl FnOnce() + use<>> {
        let finished = self.finished_at?;
        let observe = self.observer.take()?;
        let dcc = self.request.dcc_type.clone();
        let ticket = matches!(self.request.source, AssetSource::Ticket(_));
        let stage = self.stage.clone();
        let code = self.code.clone();
        let diagnostics = self.diagnostics();
        let details = self.details.clone();
        let elapsed_ms = millis(finished.saturating_duration_since(self.created_at));
        Some(move || {
            observe(super::ImportEvent::Finished {
                dcc: &dcc,
                ticket,
                stage: &stage,
                code: code.as_deref(),
                diagnostics: diagnostics.as_ref(),
                details: details.as_ref(),
                elapsed_ms,
            })
        })
    }

    /// Website polling ends after 35 minutes. If sign-in, launch, preparation
    /// and download all ran long, leave time for a final poll. Interactive
    /// clients give preparation and sign-in separate clocks.
    fn import_deadline(&self) -> Option<Instant> {
        (!self.request.interactive).then(|| self.created_at + Duration::from_secs(35 * 60 - 30))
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
/// answer. The five minutes stop while Meshy prepares. Both are the job's:
/// they stop while it waits for an account, and when it redeems the ticket
/// from the start after a new sign-in they go on with what was left.
struct TicketClock {
    /// When the five minutes run out; each spell of preparing or of waiting
    /// for an account moves it on.
    download_deadline: Instant,
    /// When preparing runs out, once Meshy first said it is preparing; each
    /// wait for an account moves it on.
    prepare_deadline: Option<Instant>,
    /// When the current spell of preparing began.
    preparing_since: Option<Instant>,
    /// When the current wait for an account began.
    waiting_since: Option<Instant>,
}

impl TicketClock {
    fn new(now: Instant) -> Self {
        Self {
            download_deadline: now + DOWNLOAD_TIMEOUT,
            prepare_deadline: None,
            preparing_since: None,
            waiting_since: None,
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

    /// The job waits for an account from `now`, also when Meshy was
    /// preparing: the five minutes and preparing stop.
    fn wait(&mut self, now: Instant) {
        self.ready(now);
        self.waiting_since = Some(now);
    }

    /// After a new sign-in the job redeems the ticket from the start at
    /// `now`: the five minutes and preparing go on with what was left of
    /// them when the wait began.
    fn redeem_again(&mut self, now: Instant) {
        let Some(since) = self.waiting_since.take() else {
            return;
        };
        let waited = now.saturating_duration_since(since);
        self.download_deadline += waited;
        if let Some(deadline) = &mut self.prepare_deadline {
            *deadline += waited;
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
        .because("prepare_timeout")
    }
}

/// Sleep `wait`, unless `deadline` comes first. Returns whether there is
/// time left after the wait: a wait that reaches the deadline sleeps until
/// it and returns `false`, so nothing more is asked or fetched at the limit.
async fn sleep_within(deadline: Instant, wait: Duration) -> bool {
    let wake = Instant::now() + wait;
    if wake >= deadline {
        tokio::time::sleep_until(deadline).await;
        return false;
    }
    tokio::time::sleep_until(wake).await;
    Instant::now() < deadline
}

/// The retries of a job's redeem and download after temporary failures:
/// [`RETRY_WAITS`], shared by both, also across waits for an account.
struct Retries(std::array::IntoIter<Duration, 2>);

impl Retries {
    fn new() -> Self {
        Self(RETRY_WAITS.into_iter())
    }

    /// After a temporary `failure` in `step`, wait to try again: the wait
    /// the failure named, otherwise the next of [`RETRY_WAITS`]. The failure
    /// ends the job when no retry is left or `deadline` comes first.
    async fn wait(
        &mut self,
        step: &str,
        failure: JobFailure,
        retry_after: Option<Duration>,
        deadline: Instant,
    ) -> Result<(), JobFailure> {
        let Some(wait) = self.0.next() else {
            return Err(failure);
        };
        if !sleep_within(deadline, retry_after.unwrap_or(wait)).await {
            return Err(failure);
        }
        tracing::info!(
            step,
            code = %failure.code,
            "temporary import download failure; trying again"
        );
        Ok(())
    }
}

/// The [`ACCOUNT_TIMEOUT`] a job may wait for a usable Meshy account, in
/// all. It runs from the first wait on, through redeeming again after a new
/// sign-in, and stops while the job starts its host and while Meshy prepares
/// the file: an account problem after either waits on what is left, and ends
/// the job at once when nothing is.
struct AccountClock {
    /// What was left when the clock last stopped.
    left: Duration,
    /// When the clock last started, while it runs.
    running_since: Option<Instant>,
}

impl AccountClock {
    fn new() -> Self {
        Self {
            left: ACCOUNT_TIMEOUT,
            running_since: None,
        }
    }

    /// The job waits for an account at `now`: the clock runs, if it was
    /// stopped. Returns when the wait runs out.
    fn run(&mut self, now: Instant) -> Instant {
        *self.running_since.get_or_insert(now) + self.left
    }

    /// At `now` the job has an account and goes on to start its host, or
    /// Meshy took the account and answered `preparing`: the clock stops.
    fn stop(&mut self, now: Instant) {
        if let Some(since) = self.running_since.take() {
            self.left = self
                .left
                .saturating_sub(now.saturating_duration_since(since));
        }
    }
}

/// Wait until a sign-in replaces `seen`, reading the credential file every
/// [`SIGN_IN_POLL`] (no network, no lock; a token refresh is no sign-in).
/// Returns `false` when `deadline` comes first: at once when it has passed,
/// so nothing is redeemed after it. A sign-in made up to the deadline is
/// still seen.
async fn wait_for_sign_in(redeemer: &dyn TicketRedeemer, seen: &SignIn, deadline: Instant) -> bool {
    if Instant::now() >= deadline {
        return false;
    }
    loop {
        if redeemer.sign_in().replaced(seen) {
            return true;
        }
        if !sleep_within(deadline, SIGN_IN_POLL).await {
            return redeemer.sign_in().replaced(seen);
        }
    }
}

/// Why the local sign-in of `redeemer` cannot redeem a ticket, when that is
/// known within [`SIGN_IN_CHECK_LIMIT`]. `None` when it can, and when it
/// cannot be told. The check runs apart from the job: giving up on it, or
/// cancelling the job, must not drop a token renewal half way.
async fn known_account_issue(redeemer: &Arc<dyn TicketRedeemer>) -> Option<RedeemFailure> {
    let redeemer = redeemer.clone();
    let check = tokio::spawn(async move { redeemer.check_sign_in().await });
    match tokio::time::timeout(SIGN_IN_CHECK_LIMIT, check).await {
        Ok(Ok(Err(failure))) if failure.is_account_issue() => Some(failure),
        _ => None,
    }
}

/// How a job that waited for an account in vain ends: with the issue it
/// waited on, which sending again does not fix by itself.
fn account_wait_failure(failure: &RedeemFailure) -> JobFailure {
    let minutes = ACCOUNT_TIMEOUT.as_secs() / 60;
    let message = match failure {
        RedeemFailure::NotLinked => format!(
            "no Meshy account was connected within {minutes} minutes; connect one and send the model again"
        ),
        RedeemFailure::AccountMismatch => format!(
            "the Meshy account that sent this model was not connected within {minutes} minutes; connect it and send the model again"
        ),
        _ => format!(
            "the Meshy account was not connected again within {minutes} minutes; connect it and send the model again"
        ),
    };
    let mut job_failure = JobFailure::new(failure.code(), message).at("awaiting_account");
    job_failure.retryable = Some(false);
    job_failure
}

/// Why one redeem, from the start, staged no file.
enum NotRedeemed {
    /// The job ends with this failure.
    Failed(JobFailure),
    /// The local account cannot redeem the ticket. `seen` is the sign-in
    /// the redeem was asked with.
    NoAccount {
        failure: RedeemFailure,
        seen: SignIn,
    },
}

impl From<JobFailure> for NotRedeemed {
    fn from(failure: JobFailure) -> Self {
        Self::Failed(failure)
    }
}

/// How a failed download ends the job.
fn fetch_failure(error: &AssetFetchError) -> JobFailure {
    let mut failure = JobFailure::new(error.error_code(), error.to_string())
        .download_step("fetch")
        .at("downloading");
    failure.retryable = Some(error.is_retryable());
    match error {
        AssetFetchError::CdnStatus { status, .. } => {
            failure.diagnostics_mut().http_status = Some(status.as_u16());
        }
        AssetFetchError::DownloadFailed(_) => failure = failure.because("download_error"),
        _ => {}
    }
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
    .because("download_timeout")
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
    /// What went wrong, as far as the service knows. Boxed as `details` is.
    pub diagnostics: Option<Box<ImportDiagnostics>>,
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
            diagnostics: None,
        }
    }

    /// The failure's facts, to fill in.
    fn diagnostics_mut(&mut self) -> &mut ImportDiagnostics {
        self.diagnostics.get_or_insert_default()
    }

    /// The failure, caused by the step `cause`.
    pub(crate) fn because(mut self, cause: &'static str) -> Self {
        self.diagnostics_mut().cause = Some(cause);
        self
    }

    /// The failure, with what the service knows of it.
    pub(crate) fn with_diagnostics(mut self, diagnostics: ImportDiagnostics) -> Self {
        self.diagnostics = (!diagnostics.is_empty()).then(|| Box::new(diagnostics));
        self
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

pub(crate) struct ResumePlan {
    pub(crate) record: JobRecord,
    pub(crate) target: ImportTarget,
    pub(crate) staged: StagedAsset,
}

/// Outcome of a resolution.
pub(crate) enum Resolution {
    /// Resume the import with the staged files.
    Resume(Box<ResumePlan>),
    /// The job was cancelled; its response.
    Cancelled(Box<JobStatusResponse>),
}

/// Why a resolution was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolveRefusal {
    NotFound,
    NotAwaitingAction,
    PolicyNotAllowed,
    StagedAssetUnavailable,
}

/// Why a cancellation was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelRefusal {
    NotFound,
    /// The import call has started.
    ImportStarted,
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

/// An import waiting for a usable Meshy account, as the gateway's own
/// pages show it: the application it goes to, the name its request gave it
/// and why it waits. Never its ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwaitingImport {
    pub job_id: String,
    pub dcc_type: String,
    pub name: Option<String>,
    /// `account_not_linked`, `account_reauth_required` or `account_mismatch`.
    pub account_issue: String,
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
        let (result, notifications) = {
            let mut jobs = self.inner.lock();
            removed.extend(jobs.tidy());
            let result = f(&mut jobs, &mut removed);
            let notifications = jobs
                .jobs
                .values_mut()
                .filter_map(JobRecord::completion)
                .collect::<Vec<_>>();
            (result, notifications)
        };
        remove_dirs(&removed);
        for notify in notifications {
            notify();
        }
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

    /// End running job `job_id` whose work stopped without ending it. Once
    /// the job is importing, the import call may have reached the scene, so
    /// its outcome is unknown and its staged files stay.
    fn abandon(&self, job_id: &str) {
        self.with(|jobs, removed| {
            let Some(job) = jobs
                .jobs
                .get_mut(job_id)
                .filter(|job| job.status == JobStatus::Running)
            else {
                return;
            };
            let failure = if job.stage == "importing" {
                JobFailure::new(
                    "outcome_unknown",
                    "the import stopped before its outcome was known; check the scene before sending it again",
                )
            } else {
                JobFailure::new("internal_error", "the import stopped unexpectedly")
            }
            .because("abandoned");
            tracing::warn!(code = %failure.code, "an import stopped without ending its job");
            removed.extend(job.fail(failure));
        });
    }

    /// Cancel job `job_id` unless its import call has started: it ends
    /// `cancelled` in the stage it is in, its staged files are removed, its
    /// ticket is dropped and its background work stops. A job that has
    /// ended is returned as it is.
    pub(crate) fn cancel(&self, job_id: &str) -> Result<JobStatusResponse, CancelRefusal> {
        self.with(|jobs, removed| {
            let job = jobs.jobs.get_mut(job_id).ok_or(CancelRefusal::NotFound)?;
            if !job.unfinished() {
                return Ok(job.to_response());
            }
            if job.status == JobStatus::Running && job.stage == "importing" {
                return Err(CancelRefusal::ImportStarted);
            }
            removed.extend(job.fail(JobFailure::new("cancelled", "Cancelled by the user")));
            job.cancelled.cancel();
            Ok(job.to_response())
        })
    }

    /// Cancel job `job_id` as [`Self::cancel`] does, but only while it waits
    /// for an account. Returns whether it did: a job that has gone on, ended
    /// or is unknown stays as it is.
    pub(crate) fn cancel_awaiting_account(&self, job_id: &str) -> bool {
        self.with(|jobs, removed| {
            let Some(job) = jobs
                .jobs
                .get_mut(job_id)
                .filter(|job| job.status == JobStatus::Running && job.stage == "awaiting_account")
            else {
                return false;
            };
            removed.extend(job.fail(JobFailure::new("cancelled", "Cancelled by the user")));
            job.cancelled.cancel();
            true
        })
    }

    /// What cancels the background work of job `job_id`.
    fn cancellation(&self, job_id: &str) -> Option<CancellationToken> {
        self.with(|jobs, _| jobs.jobs.get(job_id).map(|job| job.cancelled.clone()))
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
    fn apply(
        &self,
        job_id: &str,
        outcome: ImportOutcome,
        diagnostics: ImportDiagnostics,
    ) -> Option<Instant> {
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
                    job.diagnostics = ImportDiagnostics::default();
                    job.readback = Some(readback);
                    job.retryable = None;
                    removed.extend(job.finish());
                    None
                }
                // Nobody can answer a non-interactive job's question: it ends,
                // its staged files go, and the host was left as it was.
                ImportOutcome::NeedsAction { code, .. } if !job.request.interactive => {
                    let failure = unanswerable(&code, job).with_diagnostics(diagnostics);
                    removed.extend(job.fail(failure.at("importing")));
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
                    let failure = JobFailure::new(&code, message).with_diagnostics(diagnostics);
                    removed.extend(job.fail(failure.at("importing")));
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
                return Ok(Resolution::Cancelled(Box::new(job.to_response())));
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
            job.diagnostics = ImportDiagnostics::default();
            job.retryable = None;
            job.action_deadline = None;
            job.request.conflict_policy = policy;
            Ok(Resolution::Resume(Box::new(ResumePlan {
                record: job.clone(),
                target,
                staged,
            })))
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

    /// The jobs waiting for a Meshy account, each with when it was
    /// accepted.
    pub(crate) fn awaiting_account(&self) -> Vec<(Instant, AwaitingImport)> {
        self.with(|jobs, _| {
            jobs.jobs
                .values()
                .filter(|job| job.status == JobStatus::Running && job.stage == "awaiting_account")
                .map(|job| {
                    let waiting = AwaitingImport {
                        job_id: job.job_id.clone(),
                        dcc_type: job.request.dcc_type.clone(),
                        name: job.request.name.clone(),
                        account_issue: job
                            .account_issue
                            .clone()
                            .unwrap_or_else(|| "account_not_linked".to_string()),
                    };
                    (job.created_at, waiting)
                })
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
    /// The hosts whose start runs now, once per start.
    starting: Arc<Mutex<Vec<String>>>,
}

/// A start that runs, until it is dropped.
struct Starting<'a> {
    launches: &'a Launches,
    key: String,
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        let mut starting = self.launches.starting.lock();
        if let Some(at) = starting.iter().position(|key| *key == self.key) {
            starting.swap_remove(at);
        }
    }
}

impl Launches {
    /// The start of `dcc_type` under way, however it is spelled, or a new
    /// one. A job takes it when it is admitted, so jobs admitted while a
    /// start runs share that start even when their work begins after it
    /// ended.
    fn join(&self, dcc_type: &str) -> LaunchCell {
        self.inner
            .lock()
            .entry(dcc_key(dcc_type))
            .or_default()
            .clone()
    }

    /// Whether a start of the host with this [`dcc_key`] runs now. One that
    /// waits for a Meshy account does not yet.
    pub(crate) fn is_starting(&self, key: &str) -> bool {
        self.starting.lock().iter().any(|starting| starting == key)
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
                let key = dcc_key(dcc_type);
                self.starting.lock().push(key.clone());
                let _starting = Starting {
                    launches: self,
                    key,
                };
                match tokio::time::timeout(LAUNCH_START_TIMEOUT, host.launch_host(dcc_type)).await {
                    Ok(result) => result,
                    Err(_) => Err(HostError::new(
                        "launch_timeout",
                        format!("{dcc_type} did not start within {LAUNCH_START_TIMEOUT:?}"),
                        false,
                    )
                    .because("launch_timeout")),
                }
            })
            .await
            .clone();
        let key = dcc_key(dcc_type);
        let mut map = self.inner.lock();
        if map
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &cell))
        {
            map.remove(&key);
        }
        result
    }
}

/// Ends its job if the job's work stops before it is done: a panic, or its
/// task dropped half way (the runtime shutting down).
struct JobGuard {
    jobs: ImportJobStore,
    job_id: String,
    done: bool,
}

impl JobGuard {
    /// The work is done: leave the job as it is.
    fn done(mut self) {
        self.done = true;
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if !self.done {
            self.jobs.abandon(&self.job_id);
        }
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
    /// Run `work`, the background work of job `job_id`, until it is done or
    /// `cancelled` is: cancelling drops `work` at its next await, after the
    /// cancel ended the job. Work that stops before either (a panic, or its
    /// task dropped half way as the runtime shuts down) ends the job if it
    /// left it running. Work that is done has ended the job or left it
    /// waiting for the user, and a job resolved since may run again in other
    /// work.
    fn spawn_job(
        &self,
        job_id: String,
        cancelled: CancellationToken,
        work: impl Future<Output = ()> + Send + 'static,
    ) {
        let guard = JobGuard {
            jobs: self.jobs.clone(),
            job_id,
            done: false,
        };
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = cancelled.cancelled() => {}
                () = work => {}
            }
            guard.done();
        });
    }

    /// Import into `target`, a live instance picked by the request. A target
    /// that has not declared yet is waited for first.
    pub(crate) fn spawn_import(&self, job_id: String, target: ImportTarget) {
        let Some(cancelled) = self.jobs.cancellation(&job_id) else {
            return;
        };
        let ctx = self.clone();
        let id = job_id.clone();
        self.spawn_job(job_id, cancelled, async move {
            let Some(job) = ctx.jobs.get(&id) else {
                return;
            };
            let target = if target.awaiting_declaration {
                match ctx
                    .await_declaration(&id, &job.request, &target.instance_id, true)
                    .await
                {
                    Some(target) => target,
                    None => return,
                }
            } else {
                target
            };
            ctx.download_and_import(&id, job.request, target, AccountClock::new())
                .await;
        });
    }

    /// Start the host, wait for the instance it started to connect and
    /// declare, then import into that instance only. A ticket job without a
    /// usable Meshy account waits for one first (see
    /// [`Self::account_before_launch`]); if the user opened the host
    /// themselves meanwhile, it imports there instead of starting another.
    /// A host that is open without its connector ends the job with
    /// `host_restart_required`.
    pub(crate) fn spawn_auto_launch(&self, job_id: String) {
        let (Some(job), Some(cancelled)) =
            (self.jobs.get(&job_id), self.jobs.cancellation(&job_id))
        else {
            return;
        };
        let request = job.request;
        let mut launch = self.launches.join(&request.dcc_type);
        let ctx = self.clone();
        let id = job_id.clone();
        self.spawn_job(job_id, cancelled, async move {
            let mut account = AccountClock::new();
            let mut opened = None;
            match ctx.account_before_launch(&id, &request, &mut account).await {
                Ok(false) => {}
                Ok(true) => {
                    // The start joined at admission may be long over.
                    launch = ctx.launches.join(&request.dcc_type);
                    match ctx.opened_meanwhile(&request).await {
                        Ok(instance) => opened = instance,
                        Err(failure) => {
                            ctx.jobs.fail(&id, failure.at("launching_host"));
                            return;
                        }
                    }
                }
                Err(failure) => {
                    ctx.jobs.fail(&id, failure);
                    return;
                }
            }
            // Under the store's lock: a job cancelled by now starts nothing.
            let mut going = false;
            ctx.jobs.update(&id, |job| {
                job.stage = "launching_host".to_string();
                job.account_issue = None;
                going = true;
            });
            if !going {
                return;
            }
            if let Some((instance_id, live)) = opened {
                if let Some(target) = ctx
                    .await_declaration(&id, &request, &instance_id, live)
                    .await
                {
                    ctx.download_and_import(&id, request, target, account).await;
                }
                return;
            }
            // The start runs apart from the job: cancelling the job neither
            // stops a host that is starting nor makes another job start it
            // again.
            let started = {
                let ctx = ctx.clone();
                let dcc_type = request.dcc_type.clone();
                tokio::spawn(async move {
                    ctx.launches
                        .launch(launch, ctx.host.as_ref(), &dcc_type)
                        .await
                })
            };
            // A start that panicked stopped this work as well.
            let Ok(launched) = started.await else {
                ctx.jobs.abandon(&id);
                return;
            };
            let (instance_id, live) = match launched {
                Ok(Some(instance_id)) => (instance_id, false),
                Ok(None) => {
                    ctx.jobs.fail(
                        &id,
                        JobFailure::new(
                            "launch_failed",
                            format!(
                                "{} started but did not report its instance; open it and send again",
                                request.dcc_type
                            ),
                        )
                        .because("no_instance_id")
                        .at("launching_host"),
                    );
                    return;
                }
                Err(error) => {
                    let code = match error.code.as_str() {
                        code @ ("launch_timeout" | "ambiguous_instance" | HOST_RESTART_REQUIRED) => code,
                        _ => "launch_failed",
                    };
                    // The open host may have connected since it was looked at.
                    if code == HOST_RESTART_REQUIRED
                        && let Ok(Some(opened)) = ctx.opened_meanwhile(&request).await
                    {
                        opened
                    } else {
                        let mut failure = JobFailure::new(code, error.message);
                        if let Some(cause) = error.cause {
                            failure = failure.because(cause);
                        }
                        ctx.jobs.fail(&id, failure.at("launching_host"));
                        return;
                    }
                }
            };
            ctx.jobs.update(&id, |job| {
                job.instance_id = Some(instance_id.clone());
            });
            let Some(target) = ctx
                .await_declaration(&id, &request, &instance_id, live)
                .await
            else {
                return;
            };
            ctx.download_and_import(&id, request, target, account).await;
        });
    }

    /// Before `request`'s host is started: wait, in the `awaiting_account`
    /// stage, while this computer has no Meshy sign-in that can redeem its
    /// ticket. The wait runs on `account`, which the redeem goes on with.
    /// Returns whether the job waited, or how it ends when the wait runs out.
    /// What cannot be told before the redeem (an unreadable credential file,
    /// a network problem, another account's ticket) does not hold it up.
    async fn account_before_launch(
        &self,
        job_id: &str,
        request: &ValidatedImportRequest,
        account: &mut AccountClock,
    ) -> Result<bool, JobFailure> {
        let (AssetSource::Ticket(_), Some(redeemer)) = (&request.source, &self.redeemer) else {
            return Ok(false);
        };
        let mut waited = false;
        loop {
            let seen = redeemer.sign_in();
            let Some(failure) = known_account_issue(redeemer).await else {
                break;
            };
            let deadline = account.run(Instant::now());
            self.await_account(job_id, redeemer.as_ref(), &failure, &seen, deadline)
                .await?;
            waited = true;
        }
        account.stop(Instant::now());
        Ok(waited)
    }

    /// Wait in the `awaiting_account` stage, because of `failure`, until a
    /// sign-in replaces `seen`. Returns how the job ends when `deadline`
    /// comes first.
    async fn await_account(
        &self,
        job_id: &str,
        redeemer: &dyn TicketRedeemer,
        failure: &RedeemFailure,
        seen: &SignIn,
        deadline: Instant,
    ) -> Result<(), JobFailure> {
        self.jobs.update(job_id, |job| {
            job.stage = "awaiting_account".to_string();
            job.account_issue = Some(failure.code().to_string());
        });
        tracing::info!(code = failure.code(), "import waits for a Meshy account");
        if wait_for_sign_in(redeemer, seen, deadline).await {
            Ok(())
        } else {
            Err(account_wait_failure(failure))
        }
    }

    /// The instance of `request`'s host that is open by now, and whether it
    /// is live already: one that is still starting counts when none is live.
    /// `None` when there is none, and a failure when there are several.
    async fn opened_meanwhile(
        &self,
        request: &ValidatedImportRequest,
    ) -> Result<Option<(String, bool)>, JobFailure> {
        let wanted = dcc_key(&request.dcc_type);
        // The starting ones first: one that gets ready between the two reads
        // is then among the live ones, not missed by both.
        let booting = self.host.booting_instances().await;
        let live = self.host.live_instances().await;
        for (mut open, live) in [(live, true), (booting, false)] {
            open.retain(|entry| dcc_key(&entry.dcc_type) == wanted);
            match open.as_slice() {
                [] => {}
                [entry] => return Ok(Some((entry.instance_id.to_string(), live))),
                _ => {
                    return Err(JobFailure::new(
                        "ambiguous_instance",
                        format!(
                            "several {} instances are open; send the model again and pick one",
                            request.dcc_type
                        ),
                    ));
                }
            }
        }
        Ok(None)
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
            return fail(
                JobFailure::new(
                    "launch_failed",
                    "the started host reported an invalid instance ID",
                )
                .because("invalid_instance_id"),
            );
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
                // The versions it registered, should it close before it declares.
                self.jobs.update(job_id, |job| {
                    job.diagnostics.host_version.clone_from(&entry.version);
                    job.diagnostics
                        .adapter_version
                        .clone_from(&entry.adapter_version);
                });
                let now = SystemTime::now();
                match read_declaration(entry, now) {
                    Declaration::Missing(MissingDeclaration::Wait) if Instant::now() < deadline => {
                    }
                    Declaration::Missing(MissingDeclaration::Wait | MissingDeclaration::Retry) => {
                        let mut failure = JobFailure::new(
                            "launch_timeout",
                            format!(
                                "{} is still starting. Try importing again shortly.",
                                DccName::parse(&entry.dcc_type).display_name()
                            ),
                        );
                        failure.retryable = Some(true);
                        return fail(failure);
                    }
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
                return fail(
                    JobFailure::new(
                        "instance_offline",
                        format!("the {} instance closed before the import", request.dcc_type),
                    )
                    .because("instance_closed"),
                );
            }
            if Instant::now() >= deadline {
                return fail(
                    JobFailure::new(
                        "launch_timeout",
                        format!(
                            "{} did not connect within {LAUNCH_REGISTRATION_TIMEOUT:?}",
                            request.dcc_type
                        ),
                    )
                    .because("registration_timeout"),
                );
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn download_and_import(
        &self,
        job_id: &str,
        request: ValidatedImportRequest,
        target: ImportTarget,
        mut account: AccountClock,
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
                let contents = FileContents {
                    animation: request.animation,
                    ..FileContents::default()
                };
                self.jobs.update(job_id, |job| {
                    job.format = Some(format.clone());
                    job.contents = contents.clone();
                });
                let deadline = Instant::now() + DOWNLOAD_TIMEOUT;
                self.fetch_with_retries(
                    url,
                    format,
                    &request,
                    &contract,
                    deadline,
                    &mut Retries::new(),
                )
                .await
                .map(|staged| (staged, contents))
            }
            AssetSource::Ticket(ticket) => {
                let downloaded = self
                    .download_ticket(job_id, ticket, &request, &target, &contract, &mut account)
                    .await;
                // The job is done with its ticket.
                drop(ticket.take());
                downloaded
            }
        };
        let (staged, contents) = match downloaded {
            Ok(downloaded) => downloaded,
            Err(failure) => {
                self.jobs.fail(job_id, failure);
                return;
            }
        };
        let mut kept = false;
        let mut deadline = None;
        self.jobs.update(job_id, |job| {
            job.stage = "importing".to_string();
            job.staged = Some(staged.clone());
            deadline = job.import_deadline();
            kept = true;
        });
        if !kept {
            remove_dirs(&[staged.staging_dir]);
            return;
        }
        self.import(job_id, &target, &request, &staged, &contents, deadline)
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

    /// Download and stage `url` in `format` for `request`, fetching it
    /// again after a temporary failure (the network, or a CDN server error,
    /// timeout or rate limit) while `retries` last and before `deadline`.
    async fn fetch_with_retries(
        &self,
        url: &str,
        format: &str,
        request: &ValidatedImportRequest,
        contract: &ImportContract,
        deadline: Instant,
        retries: &mut Retries,
    ) -> Result<StagedAsset, JobFailure> {
        loop {
            let fetch = self.fetch(url, format, request, contract);
            let error = match tokio::time::timeout_at(deadline, fetch).await {
                Ok(Ok(staged)) => return Ok(staged),
                Ok(Err(error)) => error,
                Err(_) => return Err(download_timed_out("fetch")),
            };
            // The CDN or the download rules refused the file.
            if !error.is_transient() {
                return Err(fetch_failure(&error));
            }
            retries
                .wait(
                    "fetch",
                    fetch_failure(&error),
                    error.retry_after(),
                    deadline,
                )
                .await?;
        }
    }

    /// Whether `target` is still a live instance.
    async fn is_live(&self, target: &ImportTarget) -> bool {
        let Ok(uuid) = Uuid::parse_str(&target.instance_id) else {
            return false;
        };
        self.host
            .live_instances()
            .await
            .iter()
            .any(|entry| entry.instance_id == uuid)
    }

    /// Redeem the ticket and download its file. When the local account
    /// cannot redeem the ticket (none, a sign-in that is no longer valid,
    /// another account), the job waits in the `awaiting_account` stage for a
    /// new sign-in, then redeems again from the start. `account` limits the
    /// job's waits, one before it started its host included, to
    /// [`ACCOUNT_TIMEOUT`] in all; [`TicketClock`] keeps
    /// the job's [`DOWNLOAD_TIMEOUT`] and [`PREPARE_TIMEOUT`] across them,
    /// and the job's [`Retries`] are not given back by a new sign-in.
    /// Returns the staged files and what they hold.
    async fn download_ticket(
        &self,
        job_id: &str,
        ticket: &ImportTicket,
        request: &ValidatedImportRequest,
        target: &ImportTarget,
        contract: &ImportContract,
        account: &mut AccountClock,
    ) -> Result<(StagedAsset, FileContents), JobFailure> {
        let Some(redeemer) = self.redeemer.as_deref() else {
            return Err(JobFailure::new(
                "internal_error",
                "this import service does not redeem import tickets",
            ));
        };
        let formats = self.jobs.redeem_formats(job_id, &contract.formats);
        let mut clock = TicketClock::new(Instant::now());
        let mut retries = Retries::new();
        loop {
            let redeemed = self
                .redeem_and_fetch(
                    job_id,
                    redeemer,
                    ticket,
                    &formats,
                    request,
                    target,
                    contract,
                    account,
                    &mut clock,
                    &mut retries,
                )
                .await;
            let (failure, seen) = match redeemed {
                Ok(staged) => return Ok(staged),
                Err(NotRedeemed::Failed(failure)) => return Err(failure),
                Err(NotRedeemed::NoAccount { failure, seen }) => (failure, seen),
            };
            let now = Instant::now();
            clock.wait(now);
            let deadline = account.run(now);
            self.await_account(job_id, redeemer, &failure, &seen, deadline)
                .await?;
            // Meshy charges the ticket when it hands over the file: not for
            // an instance that closed during the wait.
            if !self.is_live(target).await {
                return Err(JobFailure::new(
                    "instance_offline",
                    format!(
                        "{} ({}) closed while the import waited for a Meshy account",
                        target.display_name, target.instance_short
                    ),
                )
                .because("instance_closed")
                .at("awaiting_account"));
            }
            clock.redeem_again(Instant::now());
            self.jobs.update(job_id, |job| {
                job.stage = "downloading".to_string();
                job.account_issue = None;
            });
        }
    }

    /// Redeem the ticket from the start and download its file. While Meshy
    /// prepares the file the job is in the `preparing` stage and asks again
    /// after the wait Meshy names; `account` stops meanwhile. A temporary
    /// failure of the redeem or the download is tried again while the job's
    /// `retries` last; every redeem sends the same ticket and formats.
    /// [`TicketClock`] keeps the time limits.
    #[allow(clippy::too_many_arguments)]
    async fn redeem_and_fetch(
        &self,
        job_id: &str,
        redeemer: &dyn TicketRedeemer,
        ticket: &ImportTicket,
        formats: &[String],
        request: &ValidatedImportRequest,
        target: &ImportTarget,
        contract: &ImportContract,
        account: &mut AccountClock,
        clock: &mut TicketClock,
        retries: &mut Retries,
    ) -> Result<(StagedAsset, FileContents), NotRedeemed> {
        let asset = loop {
            // An ended job holds no ticket: it asks nothing more. Asking
            // again with the same ticket is safe: Meshy charges a ticket
            // once, when it first hands over the file.
            let Some(raw) = ticket.peek() else {
                return Err(JobFailure::new(
                    "internal_error",
                    "the import ticket was already used",
                )
                .into());
            };
            // The sign-in this redeem goes out with. Without a usable one
            // Meshy is not asked.
            let seen = redeemer.sign_in();
            match seen {
                SignIn::SignedOut => {
                    let failure = RedeemFailure::NotLinked;
                    return Err(NotRedeemed::NoAccount { failure, seen });
                }
                SignIn::ReauthRequired => {
                    let failure = RedeemFailure::ReauthRequired;
                    return Err(NotRedeemed::NoAccount { failure, seen });
                }
                SignIn::SignedIn { .. } | SignIn::Unreadable => {}
            }
            // A redeem with no time left would end at once: it is not sent.
            if Instant::now() >= clock.deadline() {
                return Err(clock.timed_out("redeem").into());
            }
            let answer =
                tokio::time::timeout_at(clock.deadline(), redeemer.redeem(&raw, formats)).await;
            drop(raw);
            match answer {
                Err(_) => return Err(clock.timed_out("redeem").into()),
                Ok(Ok(RedeemAnswer::Preparing { retry_after })) => {
                    let now = Instant::now();
                    account.stop(now);
                    if clock.preparing(now) {
                        self.jobs.update(job_id, |job| {
                            job.stage = "preparing".to_string();
                        });
                    }
                    if !sleep_within(clock.deadline(), retry_after).await {
                        return Err(clock.timed_out("redeem").into());
                    }
                }
                Ok(Ok(RedeemAnswer::Ready(asset))) => break asset,
                Ok(Err(failure)) if failure.is_account_issue() => {
                    return Err(NotRedeemed::NoAccount { failure, seen });
                }
                Ok(Err(failure)) if failure.is_temporary() => {
                    let retry_after = failure.retry_after();
                    let failure = JobFailure::redeem(failure, formats);
                    retries
                        .wait("redeem", failure, retry_after, clock.deadline())
                        .await?;
                }
                Ok(Err(failure)) => return Err(JobFailure::redeem(failure, formats).into()),
            }
        };
        clock.ready(Instant::now());
        // The job is done with its ticket. One that was cancelled meanwhile
        // no longer holds it, and downloads nothing.
        if ticket.take().is_none() {
            return Err(JobFailure::new("cancelled", "the job ended before its download").into());
        }
        self.jobs.update(job_id, |job| {
            job.stage = "downloading".to_string();
        });
        let asset = redeemed_for(self.host.as_ref(), asset, formats, target, contract)?;
        let contents = FileContents {
            animation: Some(asset.animation),
            skeletal: asset.skeletal,
            animation_names: asset.animation_names,
        };
        self.jobs.update(job_id, |job| {
            job.format = Some(asset.format.clone());
            job.contents = contents.clone();
        });
        let staged = self
            .fetch_with_retries(
                &asset.url,
                &asset.format,
                request,
                contract,
                clock.deadline(),
                retries,
            )
            .await?;
        Ok((staged, contents))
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
        let id = job_id.clone();
        let cancelled = record.cancelled.clone();
        self.spawn_job(job_id, cancelled, async move {
            ctx.import(
                &id,
                &target,
                &record.request,
                &staged,
                &record.contents,
                record.import_deadline(),
            )
            .await;
        });
    }

    async fn import(
        &self,
        job_id: &str,
        target: &ImportTarget,
        request: &ValidatedImportRequest,
        staged: &StagedAsset,
        contents: &FileContents,
        deadline: Option<Instant>,
    ) {
        // Meshy packages name their images by material channel.
        let textures = meshy_texture_channels(&staged.primary_file, &staged.texture_files);
        let (outcome, diagnostics) = execute_import(
            self.host.as_ref(),
            target,
            request,
            staged,
            &textures,
            contents,
            deadline,
        )
        .await;
        let unknown =
            matches!(&outcome, ImportOutcome::Error { code, .. } if code == "outcome_unknown");
        if let Some(deadline) = self.jobs.apply(job_id, outcome, diagnostics) {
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
/// code, the command or formats the user needs, and the target's versions.
/// A ticket's format and animation are known, and checked, only once it is
/// redeemed.
// Called once per import; a refusal is the job's failure as it is.
#[allow(clippy::result_large_err)]
pub(crate) fn check_request(
    host: &dyn ImportHost,
    target: &ImportTarget,
    request: &ValidatedImportRequest,
) -> Result<(), JobFailure> {
    check_contract(host, target, request)
        .map_err(|failure| failure.with_diagnostics(ImportDiagnostics::of_target(target)))
}

#[allow(clippy::result_large_err)]
fn check_contract(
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

/// How a non-interactive job ends when its connector asks `code` instead of
/// importing: `project_already_open` for an open project, `import_failed`
/// for any other question. The messages are core's own.
fn unanswerable(code: &str, job: &JobRecord) -> JobFailure {
    let name = job
        .target
        .as_ref()
        .map_or(job.request.dcc_type.as_str(), |target| {
            target.display_name.as_str()
        });
    if code == "project_already_open" {
        JobFailure::new(
            "project_already_open",
            format!("{name} has a project open; save and close it, then send again"),
        )
    } else {
        JobFailure::new(
            "import_failed",
            format!("{name} asked a question this import cannot answer; nothing was imported"),
        )
    }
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
    host: &dyn ImportHost,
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
    let animations = asset
        .animation_names
        .as_ref()
        .map_or(0, |names| names.0.len());
    if animations > 1
        && !imports_every_animation(
            &target.dcc_type,
            contract.accepts_multiple_animations,
            &asset.format,
        )
    {
        let name = &target.display_name;
        let mut failure = JobFailure::new(
            "multiple_animations_not_supported",
            format!(
                "the {name} connector cannot import every animation of this model; update it, restart {name} and send again"
            ),
        );
        failure.command = Some(install_command(
            &target.dcc_type,
            per_project(host, &target.dcc_type),
        ));
        return Err(failure);
    }
    Ok(asset)
}

/// Whether the `dcc_type` connector brings in every animation of a file in
/// `format`: what it `declared`, else what the connectors made before the
/// declaration do in real hosts. Those of Maya and 3ds Max keep one
/// animation, TouchDesigner's cuts those of an FBX to one length, and
/// Cinema 4D's is untested.
fn imports_every_animation(dcc_type: &str, declared: Option<bool>, format: &str) -> bool {
    declared.unwrap_or_else(|| match DccName::parse(dcc_type) {
        DccName::Maya | DccName::ThreedsMax | DccName::Cinema4d => false,
        DccName::Other(name) if name == "touchdesigner" => format != "fbx",
        _ => true,
    })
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

    use meshy_dcc_transport::discovery::types::ServiceEntry;

    use super::super::host::IndexedTool;
    use super::super::types::{InstalledDccInfo, SceneImportDeclaration};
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
            interactive: true,
        }
    }

    fn insert(jobs: &mut Jobs, job: JobRecord) {
        jobs.by_request
            .insert(job.request_id.clone(), job.job_id.clone());
        jobs.jobs.insert(job.job_id.clone(), job);
    }

    fn staged(dir: &Path) -> StagedAsset {
        StagedAsset {
            staging_dir: dir.to_path_buf(),
            primary_file: dir.join("a.glb"),
            texture_dir: None,
            texture_files: Vec::new(),
            sha256: String::new(),
            format: "glb".into(),
            bytes: 0,
            receipt_path: dir.join("handoff-receipt.json"),
        }
    }

    fn ended(n: usize, code: &str, staging_dir: Option<&Path>) -> JobRecord {
        let mut job = JobRecord::running(&request(n), "importing");
        job.staged = staging_dir.map(staged);
        let _ = job.fail(JobFailure::new(code, "ended"));
        job
    }

    /// The connector's question at the end of an import, as it asked it.
    fn question(code: &str) -> ImportOutcome {
        ImportOutcome::NeedsAction {
            code: code.to_string(),
            message: "A project is open at /Users/artist/hero.spp".to_string(),
            details: serde_json::json!({
                "dirty": false, "file_name": "hero.spp",
                "allowed_policies": ["close_and_new", "import_resource"]
            }),
        }
    }

    /// An importing job of `request` with its files staged in `dir`.
    fn importing(store: &ImportJobStore, request: &ValidatedImportRequest, dir: &Path) -> String {
        let mut record = JobRecord::running(request, "importing");
        record.staged = Some(staged(dir));
        let job_id = record.job_id.clone();
        assert!(matches!(store.admit(record), Admission::Inserted(_)));
        job_id
    }

    #[test]
    fn only_website_imports_share_a_deadline_with_the_polling_client() {
        let mut job = JobRecord::running(&request(1), "importing");
        assert!(job.import_deadline().is_none());
        job.request.interactive = false;
        assert_eq!(
            job.import_deadline(),
            Some(job.created_at + Duration::from_secs(2070))
        );
    }

    /// Nobody answers a non-interactive job's question: an open project ends
    /// it with `project_already_open`, any other question with
    /// `import_failed`. It does not wait, and its staged files go at once.
    #[test]
    fn a_non_interactive_job_ends_when_its_connector_asks() {
        for (asked, code) in [
            ("project_already_open", "project_already_open"),
            ("save_required", "import_failed"),
            ("needs_action", "import_failed"),
        ] {
            let store = ImportJobStore::new();
            let dir = tempfile::tempdir().unwrap();
            let staging = dir.path().join("job");
            std::fs::create_dir(&staging).unwrap();
            let mut request = request(1);
            request.interactive = false;
            let job_id = importing(&store, &request, &staging);

            assert_eq!(
                store.apply(&job_id, question(asked), ImportDiagnostics::default()),
                None,
                "{asked}"
            );
            let job = store.get(&job_id).unwrap();
            assert_eq!(job.status, JobStatus::Error, "{asked}");
            assert_eq!(job.code.as_deref(), Some(code), "{asked}");
            assert_eq!(job.stage, "importing", "{asked}");
            assert_eq!(job.retryable, Some(false), "{asked}");
            assert_eq!(job.action_deadline, None, "{asked}");
            assert_eq!(job.details, None, "{asked}");
            let message = job.message.unwrap();
            assert!(!message.contains("artist"), "{asked}: {message}");
            assert!(job.staged.is_none(), "{asked}");
            assert!(!staging.exists(), "{asked}: the staged files are kept");
            assert!(!store.has_unfinished(), "{asked}");
        }
    }

    /// An interactive job (the management page, a link's confirmation card)
    /// still waits for the user's answer, its staged files kept.
    #[test]
    fn an_interactive_job_waits_for_an_answer() {
        let store = ImportJobStore::new();
        let dir = tempfile::tempdir().unwrap();
        let job_id = importing(&store, &request(1), dir.path());

        let deadline = store.apply(
            &job_id,
            question("project_already_open"),
            ImportDiagnostics::default(),
        );
        assert!(deadline.is_some());
        let job = store.get(&job_id).unwrap();
        assert_eq!(job.status, JobStatus::NeedsAction);
        assert_eq!(job.stage, "awaiting_resolution");
        assert_eq!(job.code.as_deref(), Some("project_already_open"));
        assert!(job.staged.is_some());
        assert!(dir.path().exists());
        assert!(store.has_unfinished());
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

    /// A job cancelled just as Meshy hands over the file downloads and
    /// imports nothing, even when its work is not stopped by the
    /// cancellation (here it runs outside the job's task).
    #[tokio::test]
    async fn a_job_cancelled_as_meshy_answers_downloads_nothing() {
        use crate::gateway::import::testing::{
            ContractFixture, MockAnswer, MockHook, MockRedeemer, gateway_state, ticket,
        };

        let dir = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let fx = ContractFixture::start(&gs).await;
        let redeemer = MockRedeemer::signed_in();
        let service = fx
            .import_service(&gs)
            .with_ticket_redeemer(redeemer.clone());
        let target = service
            .targets()
            .await
            .instances
            .into_iter()
            .find(|target| target.dcc_type == "blender")
            .unwrap();
        let mut request = self::request(1);
        request.source = AssetSource::Ticket(ImportTicket::new(ticket(1)));
        let Admission::Inserted(record) = service
            .jobs()
            .admit(JobRecord::running(&request, "downloading"))
        else {
            panic!("a new job");
        };
        let job_id = record.job_id.clone();
        let (jobs, id) = (service.jobs().clone(), job_id.clone());
        redeemer.answer(
            &ticket(1),
            MockAnswer::Hook(
                MockHook(Arc::new(move || {
                    jobs.cancel(&id).unwrap();
                })),
                Box::new(MockAnswer::Url(fx.cdn_url("/hero.glb"))),
            ),
        );

        service
            .job_context()
            .download_and_import(&job_id, record.request, target, AccountClock::new())
            .await;
        let job = service.jobs().get(&job_id).unwrap();
        assert_eq!(job.code.as_deref(), Some("cancelled"));
        assert_eq!(job.stage, "downloading");
        assert_eq!(redeemer.redeemed().len(), 1);
        assert_eq!(fx.cdn_requests(), 0, "the cancelled job downloaded");
        assert!(fx.adapter_calls().is_empty());
        assert!(fx.staged_dirs().is_empty());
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

    /// An [`ImportHost`] that panics on every call, or with `hang` never
    /// answers one.
    struct StoppingHost {
        hang: bool,
    }

    impl StoppingHost {
        async fn stop<T>(&self) -> T {
            if self.hang {
                std::future::pending().await
            } else {
                panic!("the host stopped")
            }
        }
    }

    #[async_trait::async_trait]
    impl ImportHost for StoppingHost {
        async fn live_instances(&self) -> Vec<ServiceEntry> {
            self.stop().await
        }
        fn instance_status(&self, _: &ServiceEntry) -> String {
            unreachable!()
        }
        fn is_safe_target(&self, _: &ServiceEntry) -> bool {
            unreachable!()
        }
        fn indexed_tools(&self, _: Uuid) -> Vec<IndexedTool> {
            unreachable!()
        }
        fn installed_hosts(&self) -> Vec<InstalledDccInfo> {
            unreachable!()
        }
        async fn launch_host(&self, _: &str) -> Result<Option<String>, HostError> {
            self.stop().await
        }
        async fn load_skill(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            self.stop().await
        }
        async fn call_tool(
            &self,
            _: &ServiceEntry,
            _: &str,
            _: &str,
            _: Value,
            _: &str,
            _: Duration,
        ) -> Result<Value, HostError> {
            self.stop().await
        }
    }

    fn target(awaiting_declaration: bool) -> ImportTarget {
        let contract = ImportContract {
            formats: vec!["glb".into()],
            accepts_animation: false,
            accepts_multiple_animations: None,
            max_file_size_mb: 100,
            supports_project_open_options: false,
        };
        ImportTarget {
            instance_id: "11111111-1111-4111-8111-111111111111".into(),
            instance_short: "11111111".into(),
            dcc_type: "blender".into(),
            display_name: "Blender".into(),
            host_version: None,
            adapter_version: None,
            status: "available".into(),
            import_supported: true,
            unsupported_reason: None,
            upgrade_command: None,
            import_contract: Some(contract.clone()),
            declaration: Some(SceneImportDeclaration {
                contract,
                skill: "scene".into(),
                tool: "import".into(),
            }),
            awaiting_declaration,
            reason: None,
        }
    }

    /// Start a job's work through each way a job starts, all on `host`:
    /// waiting for a declaration, starting the host, and importing a resolved
    /// job. Returns their job IDs in that order.
    fn start_stopping_jobs(ctx: &JobContext, staging: &Path) -> [String; 3] {
        let admit = |n: usize, stage: &str| {
            let record = JobRecord::running(&request(n), stage);
            let job_id = record.job_id.clone();
            assert!(matches!(ctx.jobs.admit(record), Admission::Inserted(_)));
            job_id
        };
        let waiting = admit(1, "launching_host");
        ctx.spawn_import(waiting.clone(), target(true));
        let launching = admit(2, "launching_host");
        ctx.spawn_auto_launch(launching.clone());
        let importing = admit(3, "importing");
        ctx.jobs
            .update(&importing, |job| job.staged = Some(staged(staging)));
        let record = ctx.jobs.get(&importing).unwrap();
        ctx.spawn_resume(importing.clone(), target(false), record, staged(staging));
        [waiting, launching, importing]
    }

    fn stopping_context(hang: bool) -> JobContext {
        JobContext {
            jobs: ImportJobStore::new(),
            fetcher: AssetFetcher::new(),
            host: Arc::new(StoppingHost { hang }),
            launches: Launches::default(),
            redeemer: None,
        }
    }

    /// The codes jobs `ids` ended with; `None` for one still unfinished.
    fn end_codes(jobs: &ImportJobStore, ids: &[String]) -> Vec<Option<String>> {
        ids.iter()
            .map(|id| {
                let job = jobs.get(id).unwrap();
                (job.status == JobStatus::Error).then(|| job.code.clone().unwrap_or_default())
            })
            .collect()
    }

    fn stopped_codes() -> Vec<Option<String>> {
        // Once importing, the call may have reached the scene.
        ["internal_error", "internal_error", "outcome_unknown"]
            .map(|code| Some(code.to_string()))
            .to_vec()
    }

    /// A job whose work panics still ends and stops counting as work.
    #[tokio::test]
    async fn a_job_whose_work_panics_still_ends() {
        let staging = tempfile::tempdir().unwrap();
        let ctx = stopping_context(false);
        let ids = start_stopping_jobs(&ctx, staging.path());
        let started = Instant::now();
        while ctx.jobs.has_unfinished() && started.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(end_codes(&ctx.jobs, &ids), stopped_codes());
        assert!(!ctx.jobs.has_unfinished());
        // The staged files of an unknown outcome stay for the connector.
        assert!(ctx.jobs.get(&ids[2]).unwrap().staged.is_some());
    }

    /// A job whose work is dropped half way (the runtime shutting down) still
    /// ends and stops counting as work.
    #[test]
    fn a_job_whose_work_is_dropped_still_ends() {
        let staging = tempfile::tempdir().unwrap();
        let ctx = stopping_context(true);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ids = runtime.block_on(async {
            let ids = start_stopping_jobs(&ctx, staging.path());
            tokio::time::sleep(Duration::from_millis(50)).await;
            ids
        });
        assert!(ctx.jobs.has_unfinished(), "the host never answers");
        drop(runtime);
        assert_eq!(end_codes(&ctx.jobs, &ids), stopped_codes());
        assert!(!ctx.jobs.has_unfinished());
    }

    /// Work that is done leaves its job alone, also one still running: a
    /// resolved job may run again in other work by then.
    #[tokio::test]
    async fn work_that_is_done_leaves_its_job_alone() {
        let ctx = stopping_context(true);
        let record = JobRecord::running(&request(1), "importing");
        let job_id = record.job_id.clone();
        let cancelled = record.cancelled.clone();
        assert!(matches!(ctx.jobs.admit(record), Admission::Inserted(_)));
        let (done, finished) = tokio::sync::oneshot::channel();
        ctx.spawn_job(job_id.clone(), cancelled, async move {
            let _ = done.send(());
        });
        finished.await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(ctx.jobs.get(&job_id).unwrap().status, JobStatus::Running);
        assert!(ctx.jobs.has_unfinished());
    }
}
