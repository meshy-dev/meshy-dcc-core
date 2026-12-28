//! The import service: request validation, exact-instance selection and jobs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::SystemTime;

use parking_lot::Mutex;

use axum::http::StatusCode;
use serde_json::Value;
use uuid::Uuid;

use meshy_dcc_cloud::asset::AssetFetcher;
use meshy_dcc_cloud::import_params::is_import_ticket;
use meshy_dcc_cloud::import_params::{
    MAX_IDENTIFIER_LEN, is_format, is_identifier, is_printable_text, is_safe_name,
};
use meshy_dcc_cloud::redeem::TicketRedeemer;

use crate::gateway::account::GatewayAccount;
use crate::gateway::extension::ActivityProbe;
use crate::gateway::state::GatewayState;

use super::catalog::{commands_of, install_command};
use super::host::{GatewayImportHost, ImportHost};
use super::installed::{dcc_key, normalize_dcc};
use super::jobs::{
    Admission, AwaitingImport, CancelRefusal, ImportJobStore, JobContext, JobRecord, Jobs,
    Launches, Resolution, ResolveRefusal, check_request,
};
use super::scrub::scrub_message;
use super::staging::spawn_staging_sweeper;
use super::targets::discover_targets;
use super::types::{
    AssetSource, CandidateInstance, ConflictPolicy, HostRunState, IMPORT_PROTOCOL_VERSION,
    ImportAcceptedResponse, ImportDiagnostics, ImportErrorResponse, ImportTarget, ImportTicket,
    InstalledDccInfo, JobStatus, JobStatusResponse, NON_INTERACTIVE_CONFLICT_POLICY,
    TargetsResponse, ValidatedImportRequest,
};

const ALLOWED_IMPORT_KEYS: &[&str] = &[
    "request_id",
    "dcc_type",
    "instance_id",
    "ticket",
    "url",
    "format",
    "name",
    "animation",
    "conflict_policy",
    "auto_launch_confirmed",
];

const FORBIDDEN_IMPORT_KEYS: &[&str] = &[
    "tool_slug",
    "tool",
    "path",
    "local_path",
    "file_path",
    "script",
    "code",
    "command",
    "arguments",
];

/// A refused import request: the HTTP status and the error body.
#[derive(Debug, Clone)]
pub struct ImportRejection {
    pub status: StatusCode,
    pub body: Box<ImportErrorResponse>,
}

impl ImportRejection {
    #[must_use]
    pub fn new(status: StatusCode, body: ImportErrorResponse) -> Self {
        Self {
            status,
            body: Box::new(body),
        }
    }

    /// `400` with `code`.
    #[must_use]
    pub fn bad_request(code: &str, message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            ImportErrorResponse::new(code, message),
        )
    }

    fn job_not_found(job_id: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            ImportErrorResponse::new("job_not_found", "the job does not exist or has expired"),
        )
        .named_job(job_id)
    }

    fn named_job(mut self, job_id: &str) -> Self {
        // Job IDs are generated; anything else is not echoed back.
        if job_id.starts_with("job-") && job_id.len() <= 40 && job_id.is_ascii() {
            self.body.message = format!("job '{job_id}': {}", self.body.message);
        }
        self
    }

    fn conflict(code: &str, message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            ImportErrorResponse::new(code, message),
        )
    }
}

/// Outcome of a resolution.
#[derive(Debug, Clone)]
pub enum ResolveOutcome {
    /// The import resumed (`202`).
    Resumed(ImportAcceptedResponse),
    /// The job was cancelled (`200` with the job).
    Cancelled(Box<JobStatusResponse>),
}

/// How long a request a link's confirmation handed to a page counts as an
/// import that may still start, when the page does not submit it. The page
/// submits it at once, and admitting an import takes a few seconds at most.
pub(crate) const SUBMIT_HOLD: std::time::Duration = std::time::Duration::from_secs(10);

/// Requests handed to a page to submit (see
/// [`ImportService::expect_submission`]), by request ID.
#[derive(Clone, Default)]
struct HandedOut(Arc<Mutex<HashMap<String, Handout>>>);

struct Handout {
    /// Hand-outs no submission has taken up yet.
    expected: usize,
    /// Submissions under way.
    submitting: usize,
    /// When the hand-outs not taken up lapse.
    until: tokio::time::Instant,
}

impl Handout {
    fn holds(&self, now: tokio::time::Instant) -> bool {
        self.submitting > 0 || (self.expected > 0 && self.until > now)
    }
}

impl HandedOut {
    fn expect(&self, request_id: &str) {
        let now = tokio::time::Instant::now();
        let mut handed = self.0.lock();
        handed.retain(|_, handout| handout.holds(now));
        let handout = handed.entry(request_id.to_string()).or_insert(Handout {
            expected: 0,
            submitting: 0,
            until: now,
        });
        handout.expected += 1;
        handout.until = now + SUBMIT_HOLD;
    }

    /// Take up a hand-out of `request_id`, if it has one, until the
    /// returned guard drops.
    fn submit(&self, request_id: &str) -> Option<Submission> {
        let mut handed = self.0.lock();
        let handout = handed.get_mut(request_id)?;
        handout.expected = handout.expected.saturating_sub(1);
        handout.submitting += 1;
        Some(Submission {
            handed: self.clone(),
            request_id: request_id.to_string(),
        })
    }

    fn holds(&self, request_id: &str) -> bool {
        let now = tokio::time::Instant::now();
        self.0
            .lock()
            .get(request_id)
            .is_some_and(|handout| handout.holds(now))
    }
}

/// A submission of a handed-out request, until it has its job or was
/// refused.
struct Submission {
    handed: HandedOut,
    request_id: String,
}

impl Drop for Submission {
    fn drop(&mut self) {
        let now = tokio::time::Instant::now();
        let mut handed = self.handed.0.lock();
        if let Some(handout) = handed.get_mut(&self.request_id) {
            handout.submitting = handout.submitting.saturating_sub(1);
            if !handout.holds(now) {
                handed.remove(&self.request_id);
            }
        }
    }
}

/// Facts for an entry point observing imports. Treat diagnostics and details
/// as untrusted. Only allowlisted codes may enter usage counters.
#[derive(Clone, Copy)]
pub enum ImportEvent<'a> {
    Accepted {
        dcc: &'a str,
        ticket: bool,
        received_at: SystemTime,
    },
    Refused {
        received_at: SystemTime,
        dcc: &'a str,
        ticket: bool,
        code: &'a str,
        diagnostics: Option<&'a super::ImportDiagnostics>,
        elapsed_ms: u64,
    },
    Finished {
        dcc: &'a str,
        ticket: bool,
        stage: &'a str,
        code: Option<&'a str>,
        diagnostics: Option<&'a super::ImportDiagnostics>,
        details: Option<&'a Value>,
        elapsed_ms: u64,
    },
    LinkRefused {
        dcc: &'a str,
        reason: &'a str,
    },
    Dismissed {
        dcc: &'a str,
    },
}

/// Let registered extensions observe local imports, including links that
/// were declined before a job could start.
pub fn notify_local(event: ImportEvent<'_>) {
    for extension in crate::gateway::extension::registered_loopback_extensions() {
        extension.local_import(event);
    }
}

/// Imports a Meshy CDN asset into one exact live DCC instance, as a tracked
/// job. Clones share the same jobs.
///
/// The asset comes from an import ticket, which the job redeems with the
/// local Meshy account (waiting for one when it cannot), or from a URL where
/// the service accepts URLs.
#[derive(Clone)]
pub struct ImportService {
    host: Arc<dyn ImportHost>,
    fetcher: AssetFetcher,
    jobs: ImportJobStore,
    launches: Launches,
    ui_url: Option<String>,
    redeemer: Option<Arc<dyn TicketRedeemer>>,
    accept_urls: bool,
    expect_tickets: bool,
    /// Whether someone can answer a connector's question during an import.
    interactive: bool,
    /// What a non-interactive import passes as its conflict policy.
    non_interactive_policy: ConflictPolicy,
    handed_out: HandedOut,
    observer: Option<fn(ImportEvent<'_>)>,
}

/// The import services of one gateway, for its own pages that show the
/// imports of every surface: the connect page lists those waiting for a
/// Meshy account, wherever they were sent from (the website or the
/// management page), and cancels them. It holds the services' jobs weakly,
/// so it keeps no service alive.
#[derive(Clone, Default)]
pub struct GatewayImports {
    stores: Arc<Mutex<Vec<Weak<Mutex<Jobs>>>>>,
}

impl GatewayImports {
    /// The import services of the gateway `state`, shared by registry
    /// directory like its account and its host launches. Every service
    /// [`ImportService::for_gateway`] builds is one of them.
    #[must_use]
    pub fn for_gateway(state: &GatewayState) -> Self {
        static IMPORTS: OnceLock<Mutex<HashMap<PathBuf, GatewayImports>>> = OnceLock::new();
        let mut gateways = IMPORTS.get_or_init(Mutex::default).lock();
        // Forget the gateways nothing holds any more, so tests that build many
        // do not pile them up.
        gateways.retain(|_, imports| {
            Arc::strong_count(&imports.stores) > 1
                || imports
                    .stores
                    .lock()
                    .iter()
                    .any(|jobs| jobs.strong_count() > 0)
        });
        gateways
            .entry(state.registry.registry_dir().to_path_buf())
            .or_default()
            .clone()
    }

    /// Count the jobs of `service` among this gateway's imports.
    pub fn add(&self, service: &ImportService) {
        let jobs = service.jobs.downgrade();
        let mut stores = self.stores.lock();
        stores.retain(|store| store.strong_count() > 0);
        if !stores.iter().any(|store| store.ptr_eq(&jobs)) {
            stores.push(jobs);
        }
    }

    fn stores(&self) -> Vec<ImportJobStore> {
        self.stores
            .lock()
            .iter()
            .filter_map(ImportJobStore::upgrade)
            .collect()
    }

    /// The imports waiting for a Meshy account, oldest first.
    #[must_use]
    pub fn awaiting_account(&self) -> Vec<AwaitingImport> {
        let mut waiting: Vec<_> = self
            .stores()
            .iter()
            .flat_map(ImportJobStore::awaiting_account)
            .collect();
        waiting.sort_by_key(|(accepted, _)| *accepted);
        waiting.into_iter().map(|(_, import)| import).collect()
    }

    /// Cancel job `job_id` of whichever service has it, as
    /// [`ImportService::cancel`] does, but only while it waits for an
    /// account: a page that listed the job may show it after it went on.
    /// Returns whether it did.
    #[must_use]
    pub fn cancel_awaiting_account(&self, job_id: &str) -> bool {
        self.stores()
            .iter()
            .any(|jobs| jobs.cancel_awaiting_account(job_id))
    }
}

/// The launches shared by the import services of the gateway whose registry
/// is `registry_dir`.
fn gateway_launches(registry_dir: &Path) -> Launches {
    static LAUNCHES: OnceLock<Mutex<HashMap<PathBuf, Launches>>> = OnceLock::new();
    LAUNCHES
        .get_or_init(Mutex::default)
        .lock()
        .entry(registry_dir.to_path_buf())
        .or_default()
        .clone()
}

impl ImportService {
    /// A service with its own job store. Within a Tokio runtime it also
    /// starts removing staging directories left behind by earlier runs.
    #[must_use]
    pub fn new(host: Arc<dyn ImportHost>, fetcher: AssetFetcher) -> Self {
        let jobs = ImportJobStore::new();
        spawn_staging_sweeper(&jobs, fetcher.staging_root());
        Self {
            host,
            fetcher,
            jobs,
            launches: Launches::default(),
            ui_url: None,
            redeemer: None,
            accept_urls: true,
            expect_tickets: false,
            interactive: true,
            non_interactive_policy: NON_INTERACTIVE_CONFLICT_POLICY,
            handed_out: HandedOut::default(),
            observer: None,
        }
    }

    /// A service for the gateway `state`, downloading only from the Meshy CDN
    /// and redeeming tickets with the gateway's Meshy account. The gateway's
    /// services share their host launches, so imports from the management
    /// API and from an extension start a host once, and its pages see their
    /// jobs ([`GatewayImports`]).
    #[must_use]
    pub fn for_gateway(state: &GatewayState) -> Self {
        let mut service = Self::new(
            Arc::new(GatewayImportHost::new(state.clone())),
            AssetFetcher::new(),
        )
        .with_ui_url(gateway_ui_url(state.own_port))
        .with_ticket_redeemer(Arc::new(GatewayAccount::for_gateway(state)));
        service.launches = gateway_launches(state.registry.registry_dir());
        GatewayImports::for_gateway(state).add(&service);
        service
    }

    /// Redeem import tickets with `redeemer`, and wait for its sign-in when
    /// it has none that redeems the ticket. Without a redeemer a ticket job
    /// ends with `internal_error`.
    #[must_use]
    pub fn with_ticket_redeemer(mut self, redeemer: Arc<dyn TicketRedeemer>) -> Self {
        self.redeemer = Some(redeemer);
        self
    }

    /// Whether requests may name the asset by `url` (on by default). When
    /// off, `url` is a forbidden field and a ticket is the only source.
    #[must_use]
    pub fn accepting_urls(mut self, accept: bool) -> Self {
        self.accept_urls = accept;
        self
    }

    /// Report a request without a source as `missing_ticket` even where URLs
    /// are accepted, for routes whose source is a ticket and where `url` is
    /// only a development exception.
    #[must_use]
    pub fn expecting_tickets(mut self) -> Self {
        self.expect_tickets = true;
        self
    }

    /// Submit non-interactive imports: nobody can answer a connector's
    /// question during them, as for imports from the Meshy website. A
    /// request's `conflict_policy` is not used: a connector that declares
    /// `supports_project_open_options` gets
    /// [`NON_INTERACTIVE_CONFLICT_POLICY`], and a job whose connector still
    /// answers `needs_action` ends (`project_already_open`, or
    /// `import_failed` for another question) instead of waiting.
    #[must_use]
    pub fn non_interactive(mut self) -> Self {
        self.interactive = false;
        self
    }

    /// Pass `policy` instead of [`NON_INTERACTIVE_CONFLICT_POLICY`] on
    /// non-interactive imports, to test the other choice.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_non_interactive_policy(mut self, policy: ConflictPolicy) -> Self {
        self.non_interactive_policy = policy;
        self
    }

    /// Report `ui_url` (the gateway's management page) on `targets`.
    #[must_use]
    pub fn with_ui_url(mut self, ui_url: Option<String>) -> Self {
        self.ui_url = ui_url;
        self
    }

    /// The gateway's management page, when the gateway's port is known.
    #[must_use]
    pub fn ui_url(&self) -> Option<String> {
        self.ui_url.clone()
    }

    #[cfg(test)]
    pub(crate) fn jobs(&self) -> &ImportJobStore {
        &self.jobs
    }

    #[cfg(test)]
    pub(crate) fn job_context(&self) -> JobContext {
        self.context()
    }

    /// Whether an accepted import is still running or waiting for the user.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.jobs.has_unfinished()
    }

    /// An activity probe reporting [`Self::is_busy`]. It holds only the job
    /// store, so registering it on the gateway does not keep the gateway alive.
    #[must_use]
    pub fn activity_probe(&self) -> ActivityProbe {
        let jobs = self.jobs.clone();
        Arc::new(move || jobs.has_unfinished())
    }

    fn context(&self) -> JobContext {
        JobContext {
            jobs: self.jobs.clone(),
            fetcher: self.fetcher.clone(),
            host: self.host.clone(),
            launches: self.launches.clone(),
            redeemer: self.redeemer.clone(),
        }
    }

    /// Live instances, installed hosts (and whether those without an instance
    /// are open) and the connectors this system can install.
    pub async fn targets(&self) -> TargetsResponse {
        let instances = discover_targets(self.host.as_ref()).await;
        let mut installed_dccs = self.host.installed_hosts();
        for dcc in &mut installed_dccs {
            let key = dcc_key(&dcc.dcc_type);
            if dcc.installed
                && dcc.can_auto_launch
                && !instances.iter().any(|t| dcc_key(&t.dcc_type) == key)
            {
                dcc.run_state = self.run_state(dcc, &key).await;
            }
        }
        TargetsResponse {
            protocol_version: IMPORT_PROTOCOL_VERSION,
            instances,
            installed_dccs,
            install_commands: commands_of(self.host.catalog().hosts()),
            ui_url: self.ui_url(),
        }
    }

    /// Whether `installed`, a host without a live instance, is open. One an
    /// import is starting, or whose connector registered, is still loading
    /// however long that takes.
    async fn run_state(&self, installed: &InstalledDccInfo, key: &str) -> HostRunState {
        let state = self.host.run_state(installed).await;
        let connecting = state == HostRunState::RestartRequired
            && (self.launches.is_starting(key)
                || self
                    .host
                    .booting_instances()
                    .await
                    .iter()
                    .any(|entry| dcc_key(&entry.dcc_type) == key));
        if connecting {
            HostRunState::Starting
        } else {
            state
        }
    }

    /// Observe new admissions, rejections and one final result per admitted job.
    /// Observers run outside the job store lock and must return promptly.
    #[must_use]
    pub fn with_observer(mut self, observer: fn(ImportEvent<'_>)) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Validate `raw`, pick its target instance and start the import job.
    /// `surface` is the route prefix the request came through, used only in
    /// error messages. A request ID that already has a job returns that job.
    ///
    /// # Errors
    ///
    /// The request is invalid, reuses a request ID for another request, names
    /// no single live instance that can import it, or needs the user to
    /// start or confirm the host first. The account is not checked here: a
    /// ticket job waits for one before it starts the host, or when it redeems
    /// the ticket.
    pub async fn submit(
        &self,
        raw: &Value,
        surface: &str,
    ) -> Result<ImportAcceptedResponse, ImportRejection> {
        self.submit_at(raw, surface, SystemTime::now()).await
    }

    /// Submit with the arrival time captured before reading the request body.
    /// Returns the same validation and admission errors as [Self::submit].
    pub async fn submit_at(
        &self,
        raw: &Value,
        surface: &str,
        received_at: SystemTime,
    ) -> Result<ImportAcceptedResponse, ImportRejection> {
        let started = std::time::Instant::now();
        self.submit_inner(raw, surface, received_at)
            .await
            .inspect_err(|err| {
                if let Some(observe) = self.observer {
                    observe(ImportEvent::Refused {
                        received_at,
                        dcc: raw["dcc_type"].as_str().unwrap_or_default(),
                        ticket: raw.get("ticket").is_some(),
                        code: &err.body.code,
                        diagnostics: err.body.diagnostics.as_ref(),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    });
                }
            })
    }

    async fn submit_inner(
        &self,
        raw: &Value,
        surface: &str,
        received_at: SystemTime,
    ) -> Result<ImportAcceptedResponse, ImportRejection> {
        let (validated, client_request_id) = self.validate_import_payload(raw, surface)?;
        // A request handed to the page counts as an import that may start
        // until this submission ends: by then it has its job, or none.
        let _submission = self.handed_out.submit(&validated.request_id);

        if client_request_id && let Some(existing) = self.jobs.by_request(&validated.request_id) {
            let candidate = JobRecord::running(&validated, "downloading");
            if ImportJobStore::conflicts(&candidate, &existing) {
                return Err(request_id_conflict());
            }
            return Ok(existing.accepted());
        }

        // However the request and the connector spell the DCC type.
        let wanted = dcc_key(&validated.dcc_type);
        let targets = discover_targets(self.host.as_ref()).await;
        let mut matching: Vec<ImportTarget> = targets
            .into_iter()
            .filter(|t| dcc_key(&t.dcc_type) == wanted)
            .collect();

        if let Some(ref requested_id) = validated.instance_id {
            let needle = requested_id.to_ascii_lowercase();
            matching.retain(|t| {
                let id = t.instance_id.to_ascii_lowercase();
                id == needle
                    || t.instance_short.to_ascii_lowercase() == needle
                    || id.starts_with(&needle)
            });
            if matching.is_empty() {
                return Err(ImportRejection::new(
                    StatusCode::NOT_FOUND,
                    ImportErrorResponse::new(
                        "instance_not_found",
                        format!(
                            "no live {} instance matches the requested instance_id",
                            validated.dcc_type
                        ),
                    ),
                ));
            }
        }

        match matching.len() {
            0 => self.handle_no_live_instance(validated, received_at),
            1 => self.admit_target_import(matching.remove(0), validated, received_at),
            _ => {
                let mut err = ImportErrorResponse::new(
                    "ambiguous_instance",
                    format!(
                        "several {} instances match; send the instance_id of one",
                        validated.dcc_type
                    ),
                );
                err.candidates = Some(matching.iter().map(CandidateInstance::from).collect());
                Err(ImportRejection::new(StatusCode::CONFLICT, err))
            }
        }
    }

    /// Expect a page to submit `request_id` soon: a link's confirmation
    /// handed the page that request. Until the page's submission of it ends,
    /// or [`SUBMIT_HOLD`] passes without one, [`Self::import_unsettled`]
    /// counts it as an import that may still start.
    pub fn expect_submission(&self, request_id: &str) {
        self.handed_out.expect(request_id);
    }

    /// Whether the import of `request_id` has not ended: its job runs or
    /// waits for the user, or it has no job yet and a page it was handed to
    /// may still submit it (see [`Self::expect_submission`]).
    #[must_use]
    pub fn import_unsettled(&self, request_id: &str) -> bool {
        self.import_unsettled_around(request_id, || {})
    }

    /// [`Self::import_unsettled`], running `meanwhile` between its two
    /// reads, where a test lets a submission admit its job.
    fn import_unsettled_around(&self, request_id: &str, meanwhile: impl FnOnce()) -> bool {
        // The hand-out first: a submission records its job before it lets
        // the hand-out go, so this order sees one of them.
        let handed_out = self.handed_out.holds(request_id);
        meanwhile();
        match self.jobs.by_request(request_id) {
            Some(job) => matches!(job.status, JobStatus::Running | JobStatus::NeedsAction),
            None => handed_out,
        }
    }

    /// The job a request with `request_id` already started, if any.
    #[must_use]
    pub fn job_id_for_request(&self, request_id: &str) -> Option<String> {
        self.jobs.by_request(request_id).map(|job| job.job_id)
    }

    /// Whether the job a request with `request_id` started still ran, or
    /// waited for the user, at the start of the Unix second `second`: it has
    /// not ended, or it ended then or later.
    #[must_use]
    pub fn job_ran_at(&self, request_id: &str, second: u64) -> bool {
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(second);
        self.jobs.by_request(request_id).is_some_and(|job| {
            job.finished_at.is_none_or(|finished| {
                std::time::SystemTime::now()
                    .checked_sub(finished.elapsed())
                    .is_some_and(|ended| ended >= at)
            })
        })
    }

    /// The current state of job `job_id`.
    ///
    /// # Errors
    ///
    /// No job with that ID is known.
    pub fn job(&self, job_id: &str) -> Result<JobStatusResponse, ImportRejection> {
        self.jobs
            .get(job_id)
            .map(|job| job.to_response())
            .ok_or_else(|| ImportRejection::job_not_found(job_id))
    }

    /// Resolve a job waiting for the user (`needs_action`): resume it with
    /// `close_and_new` or `import_resource`, reusing its downloaded asset, or
    /// end it with `cancel`. Of concurrent resolutions exactly one applies.
    ///
    /// # Errors
    ///
    /// The policy is unknown, the job is unknown or not waiting, the policy
    /// was not offered, or the downloaded asset is gone.
    pub fn resolve(
        &self,
        job_id: &str,
        conflict_policy: &str,
    ) -> Result<ResolveOutcome, ImportRejection> {
        let (policy, cancel) = match conflict_policy {
            "cancel" => (ConflictPolicy::Ask, true),
            other => match ConflictPolicy::parse_str(other) {
                Some(p @ (ConflictPolicy::CloseAndNew | ConflictPolicy::ImportResource)) => {
                    (p, false)
                }
                _ => {
                    return Err(ImportRejection::bad_request(
                        "invalid_conflict_policy",
                        "conflict_policy must be 'close_and_new', 'import_resource' or 'cancel'",
                    ));
                }
            },
        };
        match self.jobs.resolve(job_id, policy, cancel) {
            Ok(Resolution::Cancelled(job)) => Ok(ResolveOutcome::Cancelled(job)),
            Ok(Resolution::Resume(plan)) => {
                let accepted = plan.record.accepted();
                self.context().spawn_resume(
                    plan.record.job_id.clone(),
                    plan.target,
                    plan.record,
                    plan.staged,
                );
                Ok(ResolveOutcome::Resumed(accepted))
            }
            Err(ResolveRefusal::NotFound) => Err(ImportRejection::job_not_found(job_id)),
            Err(ResolveRefusal::NotAwaitingAction) => Err(ImportRejection::conflict(
                "job_not_awaiting_action",
                "the job is not waiting for a decision",
            )
            .named_job(job_id)),
            Err(ResolveRefusal::PolicyNotAllowed) => Err(ImportRejection::conflict(
                "policy_not_allowed",
                "the job did not offer that choice",
            )
            .named_job(job_id)),
            Err(ResolveRefusal::StagedAssetUnavailable) => Err(ImportRejection::conflict(
                "staged_asset_unavailable",
                "the downloaded asset is gone; send the import again",
            )
            .named_job(job_id)),
        }
    }

    /// Cancel job `job_id` before its import call starts: it ends with
    /// `cancelled` in the stage it was in, stops waiting, asking Meshy and
    /// downloading, removes its staged files and drops its ticket. A host it
    /// is starting keeps starting. A job that has ended is returned as it
    /// is.
    ///
    /// # Errors
    ///
    /// No job with that ID is known (`job_not_found`), or its import call
    /// has started (`job_not_cancellable`).
    pub fn cancel(&self, job_id: &str) -> Result<JobStatusResponse, ImportRejection> {
        self.jobs.cancel(job_id).map_err(|refusal| match refusal {
            CancelRefusal::NotFound => ImportRejection::job_not_found(job_id),
            CancelRefusal::ImportStarted => ImportRejection::conflict(
                "job_not_cancellable",
                "the import has started in the application and cannot be cancelled",
            )
            .named_job(job_id),
        })
    }

    /// Add `record` as a new job and start `start` on it, or return the job
    /// its request ID already has.
    fn admit(
        &self,
        mut record: JobRecord,
        received_at: SystemTime,
        start: impl FnOnce(JobContext, String),
    ) -> Result<ImportAcceptedResponse, ImportRejection> {
        record.observer = self.observer;
        match self.jobs.admit(record) {
            Admission::Inserted(record) => {
                // Both an early replay and a racing duplicate reuse the first admission.
                if let Some(observe) = self.observer {
                    observe(ImportEvent::Accepted {
                        dcc: &record.request.dcc_type,
                        ticket: matches!(record.request.source, AssetSource::Ticket(_)),
                        received_at,
                    });
                }
                let accepted = record.accepted();
                start(self.context(), record.job_id);
                Ok(accepted)
            }
            Admission::Existing(existing) => Ok(existing.accepted()),
            Admission::Conflict => Err(request_id_conflict()),
        }
    }

    fn handle_no_live_instance(
        &self,
        validated: ValidatedImportRequest,
        received_at: SystemTime,
    ) -> Result<ImportAcceptedResponse, ImportRejection> {
        let installed = self.host.installed_hosts();
        let wanted = dcc_key(&validated.dcc_type);
        let Some(info) = installed
            .into_iter()
            .find(|dcc| dcc_key(&dcc.dcc_type) == wanted && dcc.installed)
        else {
            let mut err = ImportErrorResponse::new(
                "adapter_not_installed",
                format!("no {} connector is installed", validated.dcc_type),
            );
            err.command = self
                .host
                .catalog()
                .host(&validated.dcc_type)
                .filter(|host| host.available_here)
                .map(|host| install_command(&validated.dcc_type, host.per_project));
            return Err(ImportRejection::new(StatusCode::NOT_FOUND, err));
        };

        if info.per_project {
            let mut err = ImportErrorResponse::new(
                "project_host_not_running",
                format!(
                    "{} is not running; open the project that has the connector installed",
                    info.display_name
                ),
            );
            err.per_project = Some(true);
            return Err(ImportRejection::conflict_with(err));
        }

        if info.can_auto_launch && validated.auto_launch_confirmed {
            let record = JobRecord::running(&validated, "launching_host");
            return self.admit(record, received_at, |ctx, job_id| {
                ctx.spawn_auto_launch(job_id)
            });
        }

        let mut err = ImportErrorResponse::new(
            "host_not_running",
            if info.can_auto_launch {
                format!("{} is not running; confirm to start it", info.display_name)
            } else {
                format!(
                    "{} is not running; open it and send again",
                    info.display_name
                )
            },
        );
        err.can_auto_launch = Some(info.can_auto_launch);
        err.retryable = info.can_auto_launch;
        Err(ImportRejection::conflict_with(err))
    }

    fn admit_target_import(
        &self,
        target: ImportTarget,
        validated: ValidatedImportRequest,
        received_at: SystemTime,
    ) -> Result<ImportAcceptedResponse, ImportRejection> {
        if target.awaiting_declaration {
            // Registered moments ago: wait for its declaration in the job.
            let mut record = JobRecord::running(&validated, "launching_host");
            record.instance_id = Some(target.instance_id.clone());
            // Its versions, should it close before it declares.
            record.diagnostics = ImportDiagnostics::of_target(&target);
            return self.admit(record, received_at, move |ctx, job_id| {
                ctx.spawn_import(job_id, target)
            });
        }
        if let Err(failure) = check_request(self.host.as_ref(), &target, &validated) {
            let status = match failure.code.as_str() {
                "unsupported_format" | "animation_not_supported" => {
                    StatusCode::UNPROCESSABLE_ENTITY
                }
                _ => StatusCode::CONFLICT,
            };
            let mut err = ImportErrorResponse::new(failure.code, scrub_message(&failure.message));
            err.command = failure.command;
            err.supported_formats = failure.supported_formats;
            err.diagnostics = failure.diagnostics.map(|diagnostics| *diagnostics);
            return Err(ImportRejection::new(status, err));
        }
        let mut record = JobRecord::running(&validated, "downloading");
        record.instance_id = Some(target.instance_id.clone());
        record.target = Some(target.clone());
        self.admit(record, received_at, move |ctx, job_id| {
            ctx.spawn_import(job_id, target)
        })
    }

    /// Check the body of an import request. Also returns whether the client
    /// sent the request ID (else one was generated).
    fn validate_import_payload(
        &self,
        raw: &Value,
        surface: &str,
    ) -> Result<(ValidatedImportRequest, bool), ImportRejection> {
        let Some(obj) = raw.as_object() else {
            return Err(bad_request(
                "invalid_payload",
                "request body must be a JSON object",
            ));
        };

        for key in obj.keys() {
            if FORBIDDEN_IMPORT_KEYS.contains(&key.as_str()) || (key == "url" && !self.accept_urls)
            {
                return Err(bad_request(
                    "forbidden_field",
                    format!("field '{key}' is not permitted on {surface}/import"),
                ));
            }
            if !ALLOWED_IMPORT_KEYS.contains(&key.as_str()) {
                let shown: String = key.chars().take(64).collect();
                return Err(bad_request(
                    "unknown_field",
                    format!("unknown field '{}'", scrub_message(&shown)),
                ));
            }
        }

        let dcc_type = obj
            .get("dcc_type")
            .and_then(Value::as_str)
            .map(normalize_dcc)
            .filter(|s| is_identifier(s, MAX_IDENTIFIER_LEN))
            .ok_or_else(|| {
                bad_request(
                    "invalid_dcc_type",
                    "dcc_type is required and must be a valid identifier",
                )
            })?;

        let present = |key: &str| obj.get(key).filter(|value| !value.is_null());
        // A URL names its format. A ticket's is picked when the job redeems
        // it, so a `format` sent with a ticket is not used.
        let url_format = || {
            obj.get("format")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| is_format(s) && s != "zip")
        };
        let invalid_format = || {
            bad_request(
                "invalid_format",
                "format is required and names the model format (not zip)",
            )
        };
        let source = match (present("ticket"), present("url")) {
            (Some(_), Some(_)) => {
                return Err(bad_request(
                    "invalid_payload",
                    "send either ticket or url, not both",
                ));
            }
            (None, None) => {
                return Err(if self.accept_urls && !self.expect_tickets {
                    bad_request("missing_source", "ticket or url is required")
                } else {
                    bad_request("missing_ticket", "ticket is required")
                });
            }
            // The ticket is never echoed back.
            (Some(ticket), None) => match ticket.as_str() {
                Some(ticket) if is_import_ticket(ticket) => {
                    AssetSource::Ticket(ImportTicket::new(ticket.to_string()))
                }
                _ => {
                    return Err(bad_request(
                        "invalid_ticket",
                        "ticket is not a Meshy import ticket",
                    ));
                }
            },
            (None, Some(url)) => {
                let format = url_format().ok_or_else(invalid_format)?;
                let url = url
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| bad_request("invalid_url", "url must be a non-empty string"))?;
                if let Err(err) = self.fetcher.validate_url(url) {
                    return Err(bad_request(
                        err.error_code(),
                        scrub_message(&err.to_string()),
                    ));
                }
                AssetSource::Url {
                    url: url.to_string(),
                    format,
                }
            }
        };

        let (request_id, client_request_id) = match obj.get("request_id") {
            None | Some(Value::Null) => (Uuid::new_v4().to_string(), false),
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() || !is_printable_text(trimmed) {
                    return Err(bad_request(
                        "invalid_request_id",
                        "request_id must be 1..=128 printable characters",
                    ));
                }
                (trimmed.to_string(), true)
            }
            Some(_) => {
                return Err(bad_request(
                    "invalid_request_id",
                    "request_id must be a string",
                ));
            }
        };

        let instance_id = match obj.get("instance_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().len() >= 4 => Some(s.trim().to_string()),
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(_)) => {
                return Err(bad_request(
                    "invalid_instance_id",
                    "instance_id must be at least 4 characters",
                ));
            }
            Some(_) => {
                return Err(bad_request(
                    "invalid_instance_id",
                    "instance_id must be a string",
                ));
            }
        };

        let name = match obj.get("name") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else if !is_safe_name(trimmed) {
                    return Err(bad_request(
                        "invalid_name",
                        "name must not contain path separators or traversal sequences",
                    ));
                } else {
                    Some(trimmed.to_string())
                }
            }
            Some(_) => return Err(bad_request("invalid_name", "name must be a string")),
        };

        let animation = match obj.get("animation") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => {
                return Err(bad_request(
                    "invalid_animation",
                    "animation must be a boolean",
                ));
            }
        };

        let requested_policy = match obj.get("conflict_policy") {
            None | Some(Value::Null) => ConflictPolicy::Ask,
            Some(Value::String(s)) => ConflictPolicy::parse_str(s).ok_or_else(|| {
                bad_request(
                    "invalid_conflict_policy",
                    "conflict_policy must be 'ask', 'close_and_new', or 'import_resource'",
                )
            })?,
            Some(_) => {
                return Err(bad_request(
                    "invalid_conflict_policy",
                    "conflict_policy must be a string",
                ));
            }
        };
        // A non-interactive import still checks the field, then uses its own
        // policy: nobody is there to answer a question.
        let conflict_policy = if self.interactive {
            requested_policy
        } else {
            self.non_interactive_policy
        };

        let auto_launch_confirmed = match obj.get("auto_launch_confirmed") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Err(bad_request(
                    "invalid_auto_launch_confirmed",
                    "auto_launch_confirmed must be a boolean",
                ));
            }
        };

        Ok((
            ValidatedImportRequest {
                request_id,
                dcc_type,
                instance_id,
                source,
                name,
                animation,
                conflict_policy,
                auto_launch_confirmed,
                interactive: self.interactive,
            },
            client_request_id,
        ))
    }
}

impl ImportRejection {
    fn conflict_with(body: ImportErrorResponse) -> Self {
        Self::new(StatusCode::CONFLICT, body)
    }
}

fn request_id_conflict() -> ImportRejection {
    ImportRejection::conflict(
        "request_id_conflict",
        "this request_id was already used for a different import",
    )
}

fn bad_request(code: &str, message: impl Into<String>) -> ImportRejection {
    ImportRejection::bad_request(code, message)
}

fn gateway_ui_url(port: u16) -> Option<String> {
    (port != 0).then(|| format!("http://127.0.0.1:{port}/admin"))
}

#[cfg(test)]
mod hand_out_tests {
    use super::*;
    use crate::gateway::import::jobs::Admission;

    /// A submission records its job before it lets the hand-out go, so a
    /// check that a submission's admission overtakes still sees one of them.
    #[test]
    fn an_import_admitted_during_a_check_is_still_unsettled() {
        let dir = tempfile::tempdir().unwrap();
        let gs = crate::gateway::import::testing::gateway_state(dir.path());
        let service = ImportService::for_gateway(&gs);
        let request = ValidatedImportRequest {
            request_id: "attempt-1".into(),
            dcc_type: "blender".into(),
            instance_id: None,
            source: AssetSource::Ticket(ImportTicket::new(
                "mdt_BwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSY".into(),
            )),
            name: None,
            animation: None,
            conflict_policy: ConflictPolicy::default(),
            auto_launch_confirmed: false,
            interactive: true,
        };
        service.expect_submission(&request.request_id);
        let submission = service.handed_out.submit(&request.request_id);
        assert!(submission.is_some());

        let unsettled = service.import_unsettled_around(&request.request_id, || {
            let admitted = service
                .jobs
                .admit(JobRecord::running(&request, "downloading"));
            assert!(matches!(admitted, Admission::Inserted(_)));
            drop(submission);
        });
        assert!(unsettled);
        assert!(service.import_unsettled(&request.request_id));
    }

    /// A non-interactive service checks `conflict_policy` like any other,
    /// then imports with its own policy.
    #[test]
    fn a_non_interactive_import_still_checks_its_conflict_policy() {
        let dir = tempfile::tempdir().unwrap();
        let gs = crate::gateway::import::testing::gateway_state(dir.path());
        let service = ImportService::for_gateway(&gs)
            .expecting_tickets()
            .non_interactive();
        let body = |policy: Value| {
            serde_json::json!({
                "dcc_type": "blender",
                "ticket": "mdt_BwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSY",
                "conflict_policy": policy,
            })
        };
        for policy in [serde_json::json!(42), serde_json::json!("bogus")] {
            let refused = service
                .validate_import_payload(&body(policy.clone()), "/test")
                .unwrap_err();
            assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{policy}");
            assert_eq!(refused.body.code, "invalid_conflict_policy", "{policy}");
        }
        let (request, _) = service
            .validate_import_payload(&body(serde_json::json!("close_and_new")), "/test")
            .unwrap();
        assert_eq!(request.conflict_policy, NON_INTERACTIVE_CONFLICT_POLICY);
        assert!(!request.interactive);
    }
}

#[cfg(test)]
mod launch_sharing_tests {
    use super::*;

    #[test]
    fn a_gateways_import_services_share_their_launches() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let gs = crate::gateway::import::testing::gateway_state(dir.path());
        let admin = ImportService::for_gateway(&gs);
        let website = ImportService::for_gateway(&gs);
        assert!(admin.launches.shares_with(&website.launches));
        let elsewhere = ImportService::for_gateway(
            &crate::gateway::import::testing::gateway_state(other.path()),
        );
        assert!(!admin.launches.shares_with(&elsewhere.launches));
    }
}
