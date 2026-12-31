//! Cloud-assisted and local asset import execution (`meshy-dcc import` and
//! `meshy-dcc handle-url`).

use std::path::{Path, PathBuf};
#[cfg(feature = "meshy-cloud")]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, anyhow};
#[cfg(feature = "meshy-cloud")]
use meshy_dcc_cloud::{
    AuthManager, CloudProfile, CredentialSource, HostedMcpClient, Region, TokenStore,
    dcc_type_to_consumer, validate_meshy_cdn_url,
};
use meshy_dcc_lifecycle::application::scene_import::{
    ACCOUNT_WAIT_LIMIT, ImportOutcome, JOB_LIMIT_WITHOUT_PREPARING, MissingDeclaration,
    PREPARE_LIMIT, connector_error, connector_install_command, import_call_budget,
    missing_declaration, parse_import_result,
};
use meshy_dcc_models::asset_staging::{
    DEFAULT_MAX_ASSET_BYTES, default_staging_root, sibling_texture_files, stage_local_archive,
};
use meshy_dcc_models::import_params::{
    DECLARATION_GRACE, FileContents, SceneImport, SceneImportRefusal, SceneImportRequest,
    parse_scene_import, scene_import_value,
};
use meshy_dcc_models::textures::loose_local_texture_channels;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::application::control_plane::DccControlPlane;
#[cfg(not(feature = "meshy-cloud"))]
use crate::application::handle_url::Region;
use crate::domain::refusal::{Refusal, RefusalKind};
use crate::domain::rest::LoadSkillRequest;

/// How much longer than the gateway's own limits the CLI waits for a job.
const WAIT_MARGIN: Duration = Duration::from_secs(30);
/// How long the CLI waits for a job apart from Meshy preparing the file and
/// the job waiting for a Meshy account: the gateway's limits for the rest of
/// the job, and a little more. The gateway ends every job by then, so the
/// CLI never reports a timeout for a job that still runs, which the user
/// could send again.
const IMPORT_POLL_TIMEOUT: Duration = JOB_LIMIT_WITHOUT_PREPARING.saturating_add(WAIT_MARGIN);
const IMPORT_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How long waiting for a job stops while Meshy prepares the file: the
/// gateway's ten minutes of preparing, and a little more.
const MAX_PREPARING_WAIT: Duration = PREPARE_LIMIT.saturating_add(WAIT_MARGIN);
/// How long waiting for a job stops while it waits for a Meshy account, in
/// all: the gateway's ten minutes, and a little more.
const MAX_ACCOUNT_WAIT: Duration = ACCOUNT_WAIT_LIMIT.saturating_add(WAIT_MARGIN);
/// How often a connector that is still starting is asked again whether it
/// imports.
const DECLARATION_POLL_INTERVAL: Duration = Duration::from_millis(250);
const CHECK_SCENE: &str = "The app may still be importing. Wait for it to finish and check the scene before sending again.";

/// Input source for `meshy-dcc import`.
#[derive(Debug, Clone)]
pub enum ImportSource {
    Url {
        url: String,
        format: Option<String>,
    },
    TaskId {
        task_id: String,
        format: String,
    },
    Path {
        path: PathBuf,
        format: Option<String>,
        sibling_textures: bool,
    },
}

/// Request parameters for `meshy-dcc import`.
#[derive(Debug, Clone)]
pub struct CliImportRequest {
    pub instance_id: String,
    pub source: ImportSource,
    pub name: Option<String>,
    pub conflict_policy: String,
    pub region: Option<Region>,
}

/// The gateway's import routes for programs on this computer.
const GATEWAY_IMPORTS_PATH: &str = "/admin/api/imports";

/// Parameters for submitting an async import job to the local gateway's
/// import routes (`/admin/api/imports/import`).
#[derive(Debug, Clone)]
pub struct GatewayImportRequest {
    pub request_id: String,
    pub dcc_type: String,
    pub instance_id: Option<String>,
    pub source: GatewayImportSource,
    pub name: Option<String>,
    pub conflict_policy: Option<String>,
}

/// Where the gateway gets the model: a Meshy CDN URL in `format`, or an
/// import ticket it redeems with the local Meshy sign-in (Meshy picks the
/// format then).
///
/// The custom [`std::fmt::Debug`] implementation redacts the URL and the
/// ticket.
#[derive(Clone, PartialEq, Eq)]
pub enum GatewayImportSource {
    Url { url: String, format: String },
    Ticket(String),
}

impl std::fmt::Debug for GatewayImportSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Url { format, .. } => write!(f, "Url(<redacted>, {format})"),
            Self::Ticket(_) => f.write_str("Ticket(<redacted>)"),
        }
    }
}

/// Resolved live instance routing coordinates.
#[derive(Debug, Clone)]
struct ResolvedInstance {
    instance_id: String,
    instance_short: String,
    dcc_type: String,
    adapter_version: Option<String>,
    source: Option<String>,
    /// The connector's `capabilities` (`extras.capabilities` in a local
    /// registry row).
    capabilities: Option<Value>,
    /// When the instance registered, if the gateway says so.
    registered_at: Option<SystemTime>,
}

#[cfg(not(feature = "meshy-cloud"))]
pub(crate) fn cloud_url_import_disabled() -> anyhow::Error {
    Refusal::new(
        RefusalKind::Unavailable,
        "feature_disabled",
        "cloud URL imports (`meshy-dcc import --url`) require the `meshy-cloud` feature; \
         use `--path <local-file-or-zip>` in builds without `meshy-cloud`",
    )
    .into()
}

#[cfg(not(feature = "meshy-cloud"))]
pub(crate) fn cloud_task_import_disabled() -> anyhow::Error {
    Refusal::new(
        RefusalKind::Unavailable,
        "feature_disabled",
        "cloud task imports (`meshy-dcc import --task-id`) require the `meshy-cloud` feature; \
         use `--path <local-file-or-zip>` in builds without `meshy-cloud`",
    )
    .into()
}

/// Execute `meshy-dcc import`.
pub async fn run_cli_import(
    base_url: &str,
    control: &DccControlPlane,
    req: CliImportRequest,
) -> anyhow::Result<Value> {
    #[cfg(not(feature = "meshy-cloud"))]
    match &req.source {
        ImportSource::Url { .. } => {
            let _ = (base_url, control);
            return Err(cloud_url_import_disabled());
        }
        ImportSource::TaskId { .. } => {
            let _ = (base_url, control);
            return Err(cloud_task_import_disabled());
        }
        ImportSource::Path { .. } => {}
    }

    let instance = resolve_live_instance(control, &req.instance_id).await?;

    match req.source {
        ImportSource::Path {
            path,
            format,
            sibling_textures,
        } => {
            import_local_path(
                control,
                &instance,
                &path,
                format.as_deref(),
                sibling_textures,
                req.name.as_deref(),
                &req.conflict_policy,
            )
            .await
        }
        ImportSource::Url { url, format } => {
            #[cfg(not(feature = "meshy-cloud"))]
            {
                let _ = (base_url, url, format, req.name, req.conflict_policy);
                Err(cloud_url_import_disabled())
            }
            #[cfg(feature = "meshy-cloud")]
            {
                let validated = validate_meshy_cdn_url(&url).map_err(|err| {
                    Refusal::new(
                        RefusalKind::InvalidInput,
                        "disallowed_url",
                        format!("import URL rejected: {err}"),
                    )
                })?;
                let resolved_format = url_import_format(format, validated.path())?;

                submit_and_poll_gateway_import(
                    base_url,
                    GatewayImportRequest {
                        request_id: uuid::Uuid::new_v4().to_string(),
                        dcc_type: instance.dcc_type,
                        instance_id: Some(instance.instance_id),
                        source: GatewayImportSource::Url {
                            url: validated.to_string(),
                            format: resolved_format,
                        },
                        name: req.name,
                        conflict_policy: Some(req.conflict_policy),
                    },
                )
                .await
            }
        }
        ImportSource::TaskId { task_id, format } => {
            #[cfg(not(feature = "meshy-cloud"))]
            {
                let _ = (
                    base_url,
                    task_id,
                    format,
                    req.name,
                    req.conflict_policy,
                    req.region,
                );
                Err(cloud_task_import_disabled())
            }
            #[cfg(feature = "meshy-cloud")]
            {
                let signed_url =
                    resolve_task_download_url(&task_id, &format, &instance.dcc_type, req.region)
                        .await?;

                submit_and_poll_gateway_import(
                    base_url,
                    GatewayImportRequest {
                        request_id: uuid::Uuid::new_v4().to_string(),
                        dcc_type: instance.dcc_type,
                        instance_id: Some(instance.instance_id),
                        source: GatewayImportSource::Url {
                            url: signed_url,
                            format,
                        },
                        name: req.name,
                        conflict_policy: Some(req.conflict_policy),
                    },
                )
                .await
            }
        }
    }
}

/// How long naming the Meshy account may take: a status or an error waits for
/// it.
#[cfg(feature = "meshy-cloud")]
pub(crate) const ACCOUNT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Resolve a signed Meshy CDN URL via Hosted MCP `download_model`.
#[cfg(feature = "meshy-cloud")]
pub async fn resolve_task_download_url(
    task_id: &str,
    format: &str,
    dcc_type: &str,
    region_override: Option<Region>,
) -> anyhow::Result<String> {
    let store = TokenStore::default_store();
    let region = region_override
        .or_else(|| store.load().ok().flatten().map(|stored| stored.region()))
        .unwrap_or(Region::Global);
    let profile = CloudProfile::from_env(region);
    task_download_url(AuthManager::new(store, profile)?, task_id, format, dcc_type).await
}

#[cfg(feature = "meshy-cloud")]
async fn task_download_url(
    auth: AuthManager,
    task_id: &str,
    format: &str,
    dcc_type: &str,
) -> anyhow::Result<String> {
    let auth = Arc::new(auth);
    let mcp = HostedMcpClient::new(Arc::clone(&auth));

    let consumer = dcc_type_to_consumer(dcc_type);
    let downloaded = match mcp
        .download_model(task_id, format, Some(&consumer), Some(true))
        .await
    {
        Ok(downloaded) => downloaded,
        Err(err) => {
            let context = if err.is_task_not_found() {
                task_not_found_message(task_id, &account_in_words(&auth, mcp).await)
            } else {
                format!("Hosted MCP download_model failed for task '{task_id}' ({format})")
            };
            return Err(anyhow::Error::new(err).context(context));
        }
    };

    let validated = validate_meshy_cdn_url(&downloaded.url).map_err(|err| {
        Refusal::new(
            RefusalKind::InvalidInput,
            "disallowed_download_url",
            format!("Hosted MCP returned a non-allowlisted download URL: {err}"),
        )
    })?;
    Ok(validated.to_string())
}

/// Whose tasks an import can see, for an error: the credential calls are made
/// with, and the account when Meshy tells it.
#[cfg(feature = "meshy-cloud")]
async fn account_in_words(auth: &AuthManager, mcp: HostedMcpClient) -> String {
    let source = auth.resolve_bearer_token().await.map(|used| used.source);
    let account = match source {
        Ok(CredentialSource::EnvApiKey) => "the Meshy account of MESHY_API_KEY",
        _ => "the signed-in Meshy account",
    };
    let known = mcp
        .with_call_timeout(ACCOUNT_LOOKUP_TIMEOUT)
        .get_account()
        .await
        .unwrap_or_default();
    match (known.email, known.plan) {
        (Some(email), _) => format!("{account} ({email})"),
        (None, Some(plan)) => format!("{account} (no email, plan {plan})"),
        (None, None) => account.to_string(),
    }
}

/// Meshy gives every task the caller cannot read the same answer, so this
/// names what it can be.
#[cfg(feature = "meshy-cloud")]
fn task_not_found_message(task_id: &str, account: &str) -> String {
    format!(
        "Meshy has no task '{task_id}' that {account} can import by ID. The task may belong to \
         another account, a workspace or the other Meshy site (`--region`), or be visible only to \
         the API and the CLI. If you can get the file another way, download it and import it with \
         `meshy-dcc import --path`"
    )
}

/// The cancel routes of the import jobs this command waits for: an interrupt
/// cancels them instead of leaving them to go on without it.
static WAITING_JOBS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn waiting_jobs() -> std::sync::MutexGuard<'static, Vec<String>> {
    WAITING_JOBS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A job this command waits for, until dropped.
struct WaitingJob(String);

impl WaitingJob {
    fn new(cancel_url: String) -> Self {
        waiting_jobs().push(cancel_url.clone());
        Self(cancel_url)
    }
}

impl Drop for WaitingJob {
    fn drop(&mut self) {
        forget_one(&mut waiting_jobs(), &self.0);
    }
}

/// Imports this command has submitted whose job it does not know yet.
static SUBMITTING: AtomicUsize = AtomicUsize::new(0);

/// Longest an interrupt waits for the gateway to answer the imports being
/// submitted, so it can cancel the jobs they start.
const SUBMIT_WAIT: Duration = Duration::from_secs(5);

/// An import being submitted, until its job is a [`WaitingJob`] or it has
/// none.
struct Submitting;

impl Submitting {
    fn new() -> Self {
        SUBMITTING.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Submitting {
    fn drop(&mut self) {
        SUBMITTING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Forget one wait on the job cancelled at `cancel_url`: another wait may
/// follow the same job.
fn forget_one(waits: &mut Vec<String>, cancel_url: &str) {
    if let Some(at) = waits.iter().position(|url| url == cancel_url) {
        waits.swap_remove(at);
    }
}

/// Set once an interrupt starts cancelling this command's imports.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// Whether an interrupt is cancelling this command's imports. The interrupt
/// ends the command as cancelled, so a failure the command sees meanwhile,
/// such as its job ending as cancelled, must not end it with another code.
pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// Cancel the import jobs this command waits for, on an interrupt, also the
/// jobs of imports the gateway has yet to answer. A job whose import has
/// started in the application cannot be cancelled and finishes.
pub async fn cancel_waiting_imports() {
    INTERRUPTED.store(true, Ordering::SeqCst);
    let since = Instant::now();
    while SUBMITTING.load(Ordering::SeqCst) > 0 && since.elapsed() < SUBMIT_WAIT {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let urls = std::mem::take(&mut *waiting_jobs());
    if urls.is_empty() {
        return;
    }
    let Ok(http) = meshy_dcc_gateway_ensure::local_client_builder()
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return;
    };
    for url in urls {
        let _ = http.post(&url).send().await;
    }
}

/// Cancel the gateway's import job `job_id` while it can still be
/// cancelled. Best effort: a job left behind ends by itself.
pub async fn cancel_gateway_import(base_url: &str, job_id: &str) {
    let Ok(http) = meshy_dcc_gateway_ensure::local_client_builder()
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return;
    };
    let trimmed = base_url.trim_end_matches('/');
    let _ = http
        .post(format!(
            "{trimmed}{GATEWAY_IMPORTS_PATH}/jobs/{job_id}/cancel"
        ))
        .send()
        .await;
}

/// What to tell the user when the job starts waiting for a Meshy account
/// because of `issue`.
fn account_wait_notice(issue: &str) -> String {
    let why = match issue {
        "account_reauth_required" => "the Meshy sign-in on this computer has expired",
        "account_mismatch" => {
            "the model belongs to another Meshy account, or to the other Meshy site"
        }
        _ => "this computer is not signed in to Meshy",
    };
    format!(
        "Waiting for a Meshy account: {why}. Sign in with `meshy-dcc auth login` (add `--region cn` for an account on meshy.cn), or in the Meshy DCC window, and the import goes on; press Ctrl-C to cancel it."
    )
}

/// What the user was told about the job waiting for a Meshy account: they
/// are told when it starts waiting, when the reason changes, and when it
/// waits again after going on.
#[derive(Default)]
struct AccountWaitNotices {
    /// The reason last told, while the job waits.
    told: Option<String>,
}

impl AccountWaitNotices {
    /// The notice for running `job`, when there is something new to tell.
    fn for_job(&mut self, job: &Value) -> Option<String> {
        if job.get("stage").and_then(Value::as_str) != Some("awaiting_account") {
            self.told = None;
            return None;
        }
        let issue = job
            .get("account_issue")
            .and_then(Value::as_str)
            .unwrap_or("account_not_linked");
        if self.told.as_deref() == Some(issue) {
            return None;
        }
        self.told = Some(issue.to_string());
        Some(account_wait_notice(issue))
    }
}

/// A stage the gateway limits on its own, apart from the job as a whole.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnLimit {
    /// Meshy preparing the file.
    Preparing,
    /// The job waiting for a Meshy account.
    AwaitingAccount,
}

impl OwnLimit {
    fn of(stage: Option<&str>) -> Option<Self> {
        match stage {
            Some("preparing") => Some(Self::Preparing),
            Some("awaiting_account") => Some(Self::AwaitingAccount),
            _ => None,
        }
    }
}

/// How long the CLI waits for a job. Meshy preparing the file and the job
/// waiting for a Meshy account do not count toward [`IMPORT_POLL_TIMEOUT`]:
/// the gateway gives each ten minutes of its own. Each has its own limit
/// instead ([`MAX_PREPARING_WAIT`], [`MAX_ACCOUNT_WAIT`]), so a job that
/// stays in one past the gateway's limit does not keep the CLI waiting. As
/// at the gateway, each counts across the job: also when a new sign-in
/// redeems the ticket from the start, and whether or not the CLI saw the
/// wait for an account between.
struct JobWait {
    /// When the wait ends outside those stages; each spell of them moves it on.
    deadline: Instant,
    /// The limited stage the job was last seen in, and since when.
    current: Option<(OwnLimit, Instant)>,
    preparing: Duration,
    awaiting_account: Duration,
}

impl JobWait {
    fn new(now: Instant) -> Self {
        Self {
            deadline: now + IMPORT_POLL_TIMEOUT,
            current: None,
            preparing: Duration::ZERO,
            awaiting_account: Duration::ZERO,
        }
    }

    /// The job was in `stage` at `now`.
    fn saw(&mut self, stage: Option<&str>, now: Instant) {
        let next = OwnLimit::of(stage);
        if let Some((current, since)) = self.current {
            if Some(current) == next {
                return;
            }
            let spent = now.saturating_duration_since(since);
            self.deadline += spent;
            match current {
                OwnLimit::Preparing => self.preparing += spent,
                OwnLimit::AwaitingAccount => self.awaiting_account += spent,
            }
        }
        self.current = next.map(|limit| (limit, now));
    }

    /// Why the wait is over at `now`, as the end of the timeout message, or
    /// `None` while it goes on.
    fn over(&self, now: Instant) -> Option<&'static str> {
        let Some((current, since)) = self.current else {
            return (now >= self.deadline).then_some("");
        };
        let (spent, limit, why) = match current {
            OwnLimit::Preparing => (
                self.preparing,
                MAX_PREPARING_WAIT,
                ": Meshy was still preparing the file after 10 minutes",
            ),
            OwnLimit::AwaitingAccount => (
                self.awaiting_account,
                MAX_ACCOUNT_WAIT,
                ": it was still waiting for a Meshy account after 10 minutes",
            ),
        };
        (spent + now.saturating_duration_since(since) > limit).then_some(why)
    }
}

/// Submit an import job to `POST <gateway>/admin/api/imports/import` and poll
/// `GET <gateway>/admin/api/imports/jobs/{job_id}` until terminal or
/// `needs_action`. These routes serve local programs on this computer and do
/// not depend on website imports (`MESHY_DCC_WEBAPP_IMPORT`).
pub async fn submit_and_poll_gateway_import(
    base_url: &str,
    req: GatewayImportRequest,
) -> anyhow::Result<Value> {
    // The gateway is on this computer: never send the request (and the ticket
    // or signed URL in it) through a proxy.
    let http = meshy_dcc_gateway_ensure::local_client_builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let trimmed = base_url.trim_end_matches('/');
    let import_url = format!("{trimmed}{GATEWAY_IMPORTS_PATH}/import");

    let mut body = Map::new();
    body.insert("request_id".to_string(), json!(req.request_id));
    body.insert("dcc_type".to_string(), json!(req.dcc_type));
    match req.source {
        GatewayImportSource::Url { url, format } => {
            body.insert("url".to_string(), json!(url));
            body.insert("format".to_string(), json!(format));
        }
        GatewayImportSource::Ticket(ticket) => {
            body.insert("ticket".to_string(), json!(ticket));
        }
    }
    if let Some(instance_id) = req.instance_id {
        body.insert("instance_id".to_string(), json!(instance_id));
    }
    if let Some(name) = req.name {
        body.insert("name".to_string(), json!(name));
    }
    if let Some(conflict_policy) = req.conflict_policy {
        body.insert("conflict_policy".to_string(), json!(conflict_policy));
    }

    let submitting = Submitting::new();
    let response = http
        .post(&import_url)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .json(&Value::Object(body))
        .send()
        .await
        .with_context(|| format!("failed to reach local gateway at {import_url}"))?;

    let status = response.status();
    let payload: Value = response.json().await.unwrap_or(Value::Null);

    if status == reqwest::StatusCode::CONFLICT {
        let code = payload
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("import_conflict");
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("gateway reported a conflict while admitting import");
        return Err(
            Refusal::new(RefusalKind::Conflict, "import_conflict", message)
                .with_details(json!({ "code": code, "response": payload }))
                .into(),
        );
    }

    if status == reqwest::StatusCode::NOT_FOUND {
        // The import routes answer a missing target with a JSON message; a bare
        // 404 means this gateway does not serve the routes at all.
        let Some(message) = payload.get("message").and_then(Value::as_str) else {
            return Err(Refusal::new(
                RefusalKind::NotFound,
                "import_unavailable",
                format!(
                    "the local gateway does not serve {GATEWAY_IMPORTS_PATH}: its management API is turned off or it is older than this CLI"
                ),
            )
            .into());
        };
        return Err(
            Refusal::new(RefusalKind::NotFound, "import_target_not_found", message)
                .with_details(payload)
                .into(),
        );
    }

    if !status.is_success() {
        anyhow::bail!(
            "gateway {GATEWAY_IMPORTS_PATH}/import returned HTTP {}: {}",
            status.as_u16(),
            failure_text(&payload, "gateway import request failed")
        );
    }

    let Some(job_id) = payload.get("job_id").and_then(Value::as_str) else {
        return Ok(payload);
    };

    let job_url = format!("{trimmed}{GATEWAY_IMPORTS_PATH}/jobs/{job_id}");
    let _waiting = WaitingJob::new(format!("{job_url}/cancel"));
    drop(submitting);
    let mut wait = JobWait::new(Instant::now());
    let mut notices = AccountWaitNotices::default();
    loop {
        if let Some(why) = wait.over(Instant::now()) {
            anyhow::bail!("timed out waiting for import job '{job_id}'{why}. {CHECK_SCENE}");
        }
        let poll = http
            .get(&job_url)
            .header("accept", "application/json")
            .send()
            .await
            .with_context(|| format!("failed polling import job '{job_id}'"))?;
        let poll_status = poll.status();
        let job: Value = poll.json().await.unwrap_or(Value::Null);
        if !poll_status.is_success() {
            anyhow::bail!(
                "gateway {GATEWAY_IMPORTS_PATH}/jobs/{job_id} returned HTTP {}",
                poll_status.as_u16()
            );
        }

        match job.get("status").and_then(Value::as_str) {
            Some("running") | Some("pending") => {
                if let Some(notice) = notices.for_job(&job) {
                    eprintln!("{notice}");
                }
                wait.saw(job.get("stage").and_then(Value::as_str), Instant::now());
                tokio::time::sleep(IMPORT_POLL_INTERVAL).await;
            }
            Some("ok") | Some("needs_action") => return Ok(job),
            Some("error") if job["code"] == "launch_timeout" && job["retryable"] == true => {
                return Err(starting_refusal(failure_text(
                    &job,
                    "The app is still starting. Try again shortly.",
                )));
            }
            Some("error") => return Err(anyhow!("{}", failure_text(&job, "import job failed"))),
            _ => return Ok(job),
        }
    }
}

/// An import failure as one line: its message, code, the formats the target
/// takes and the command that fixes it, when the gateway sent them.
fn failure_text(body: &Value, fallback: &str) -> String {
    let mut text = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(fallback)
        .to_string();
    if let Some(code) = body.get("code").and_then(Value::as_str) {
        text.push_str(&format!(" ({code})"));
        if code == "outcome_unknown" {
            text.push(' ');
            text.push_str(CHECK_SCENE);
        }
    }
    if let Some(formats) = body.get("supported_formats").and_then(Value::as_array) {
        let formats: Vec<&str> = formats.iter().filter_map(Value::as_str).collect();
        text.push_str(&format!("; supported formats: {}", formats.join(", ")));
    }
    if let Some(command) = body.get("command").and_then(Value::as_str) {
        text.push_str(&format!("; run `{command}`"));
    }
    text
}

/// Import a file on this computer into `instance` through the scene import
/// tool its connector declared (`capabilities.scene_import`), and judge the
/// answer as the gateway's import service does.
async fn import_local_path(
    control: &DccControlPlane,
    instance: &ResolvedInstance,
    path: &Path,
    format: Option<&str>,
    sibling_textures: bool,
    name: Option<&str>,
    conflict_policy: &str,
) -> anyhow::Result<Value> {
    if !path.is_file() {
        return Err(Refusal::new(
            RefusalKind::NotFound,
            "file_not_found",
            format!(
                "local asset path does not exist or is not a file: {}",
                path.display()
            ),
        )
        .into());
    }
    let canonical = std::fs::canonicalize(path)
        .with_context(|| format!("canonicalizing local asset path {}", path.display()))?;
    let instance = &await_declaration(control, instance).await?;
    let declared = declared_scene_import(instance)?;
    let is_zip = canonical
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));

    let (staged_dir, local_path, model_name, format, textures) = if is_zip {
        let requested_format = format
            .map(|f| f.trim().to_ascii_lowercase())
            .filter(|f| !f.is_empty())
            .ok_or_else(|| {
                Refusal::new(
                    RefusalKind::InvalidInput,
                    "missing_format",
                    "local .zip archives require --format <glb|fbx|obj|...>",
                )
            })?;
        if !declared.formats.contains(&requested_format) {
            return Err(Refusal::new(
                RefusalKind::InvalidInput,
                "unsupported_format",
                format!(
                    "{} imports {}, not {requested_format}",
                    instance.dcc_type,
                    declared.formats.join(", ")
                ),
            )
            .with_details(json!({"supported_formats": declared.formats}))
            .into());
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let staged = stage_local_archive(
            &canonical,
            &default_staging_root(),
            &request_id,
            &requested_format,
            DEFAULT_MAX_ASSET_BYTES,
            DEFAULT_MAX_ASSET_BYTES.saturating_mul(4),
        )
        .map_err(|err| {
            Refusal::new(
                RefusalKind::InvalidInput,
                "invalid_local_archive",
                format!("could not stage local archive: {err}"),
            )
        })?;
        let textures = staged.texture_channels();
        (
            Some(staged.staging_dir),
            staged.primary_file,
            staged.model_name,
            staged.format,
            textures,
        )
    } else {
        let format = format
            .map(|f| f.trim().to_ascii_lowercase())
            .or_else(|| infer_format_from_path(&canonical))
            .ok_or_else(|| {
                Refusal::new(
                    RefusalKind::InvalidInput,
                    "missing_format",
                    "could not infer the asset format from the file name; pass --format <glb|fbx|obj|...>",
                )
            })?;
        // A matching image can be a preview. Supplying a texture map tells
        // connectors to replace materials that the native importer reads.
        let textures = if sibling_textures {
            loose_local_texture_channels(&canonical, &sibling_texture_files(&canonical))
        } else {
            Default::default()
        };
        let model_name = canonical
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string();
        (None, canonical, model_name, format, textures)
    };
    if !declared.formats.contains(&format) {
        if let Some(dir) = staged_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        return Err(Refusal::new(
            RefusalKind::InvalidInput,
            "unsupported_format",
            format!(
                "{} imports {}, not {format}",
                instance.dcc_type,
                declared.formats.join(", ")
            ),
        )
        .with_details(json!({"supported_formats": declared.formats}))
        .into());
    }

    // As in the gateway's import: the tool call below reports a skill that is
    // really missing.
    let deadline = Instant::now()
        + import_call_budget(
            &FileContents::default(),
            declared.accepts_animation,
            &format,
        );
    let _ = control
        .load_skill(LoadSkillRequest {
            body: json!({
                "skill_name": declared.skill,
                "dcc_type": instance.dcc_type,
                "instance_id": instance.instance_id,
            }),
        })
        .await;

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        if let Some(dir) = staged_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        anyhow::bail!("loading the import tool timed out before the import was sent");
    }
    let arguments = SceneImportRequest {
        local_path: &local_path,
        model_name: &model_name,
        format: &format,
        name,
        animation: None,
        skeletal: None,
        animation_names: None,
        conflict_policy: declared
            .supports_project_open_options
            .then_some(conflict_policy),
        textures: &textures,
    }
    .to_arguments();
    // The bare declared tool on the exact instance; the gateway adds the
    // instance prefix.
    let call_result = control
        .call(
            declared.tool.clone(),
            Some(instance.dcc_type.clone()),
            Some(instance.instance_id.clone()),
            arguments,
            None,
            remaining,
        )
        .await;
    let answer = match call_result {
        Ok(answer) => answer,
        Err(err) => {
            // A local HTTP timeout can leave the host reading staged files.
            if err.chain().any(|cause| {
                cause
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(reqwest::Error::is_timeout)
            }) {
                anyhow::bail!("The import timed out (outcome_unknown). {CHECK_SCENE}");
            }
            return Err(err);
        }
    };
    let result = answer
        .get("result")
        .filter(|inner| inner.get("content").is_some() || inner.get("structuredContent").is_some())
        .unwrap_or(&answer);
    let outcome = parse_import_result(result, declared.supports_project_open_options);
    if matches!(&outcome, ImportOutcome::Error { code, .. } if code == "outcome_unknown") {
        anyhow::bail!("The import timed out (outcome_unknown). {CHECK_SCENE}");
    }
    if let Some(dir) = staged_dir {
        let _ = std::fs::remove_dir_all(dir);
    }
    match outcome {
        ImportOutcome::Ok { readback, message } => Ok(json!({
            "status": "ok",
            "instance_id": instance.instance_id,
            "dcc_type": instance.dcc_type,
            "message": message,
            "readback": readback,
        })),
        ImportOutcome::NeedsAction {
            code,
            message,
            details,
        } => Err(Refusal::new(
            RefusalKind::Conflict,
            "needs_action",
            format!("{message}; choose with --conflict-policy"),
        )
        .with_details(json!({"code": code, "details": details}))
        .into()),
        ImportOutcome::Error { code, message } => {
            let mut message = message;
            let mut details = json!({"code": code});
            if let Some(reason) = connector_error(result) {
                // The code stands in for a missing `error_message`.
                if message == reason.code {
                    message = reason.message.unwrap_or(message);
                }
                if !message.contains(&reason.code) {
                    message = format!("{message} ({})", reason.code);
                }
                details["connector_code"] = reason.code.into();
            }
            Err(
                Refusal::new(RefusalKind::Conflict, "import_failed", message)
                    .with_details(details)
                    .into(),
            )
        }
    }
}

fn starting_refusal(message: String) -> anyhow::Error {
    Refusal::new(RefusalKind::Unavailable, "launch_timeout", message)
        .with_details(json!({"code": "launch_timeout"}))
        .into()
}

/// `instance` once its connector says whether it imports. As in the
/// gateway's import, one that registered a moment ago gets time to: it says
/// so on a heartbeat after it starts.
async fn await_declaration(
    control: &DccControlPlane,
    instance: &ResolvedInstance,
) -> anyhow::Result<ResolvedInstance> {
    let mut instance = instance.clone();
    // Its own limit too, should the clock have been set back.
    let deadline = Instant::now() + DECLARATION_GRACE;
    while scene_import_value(instance.capabilities.as_ref()).is_none() {
        match missing_declaration(
            &instance.dcc_type,
            instance.adapter_version.as_deref(),
            instance.source.as_deref(),
            instance.registered_at,
            SystemTime::now(),
        ) {
            MissingDeclaration::Upgrade => break,
            MissingDeclaration::Wait if Instant::now() < deadline => {}
            _ => {
                return Err(starting_refusal(format!(
                    "{} is still starting. Try importing again shortly.",
                    instance.dcc_type
                )));
            }
        }
        tokio::time::sleep(DECLARATION_POLL_INTERVAL).await;
        instance = resolve_live_instance(control, &instance.instance_id).await?;
    }
    Ok(instance)
}

/// `registered_at` of an instance row: Unix seconds from the gateway, a
/// `SystemTime` in a local registry row.
fn registered_at(row: &Value) -> Option<SystemTime> {
    let value = row.get("registered_at")?;
    match value.as_u64() {
        Some(secs) => SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs)),
        None => serde_json::from_value(value.clone()).ok(),
    }
}

/// The instance's valid `scene_import` declaration, or why it cannot import.
fn declared_scene_import(instance: &ResolvedInstance) -> anyhow::Result<SceneImport> {
    parse_scene_import(scene_import_value(instance.capabilities.as_ref())).map_err(|refusal| {
        let (reason, message, command) = match refusal {
            SceneImportRefusal::Missing => (
                "adapter_upgrade_required",
                "its connector predates the standard scene import; update the connector",
                Some(connector_install_command(&instance.dcc_type)),
            ),
            SceneImportRefusal::Invalid => (
                "adapter_capability_invalid",
                "its connector's scene import declaration is not valid; update the connector",
                Some(connector_install_command(&instance.dcc_type)),
            ),
            SceneImportRefusal::NotSupported => (
                "import_not_supported",
                "this application does not import models",
                None,
            ),
            SceneImportRefusal::NewerVersion => (
                "core_upgrade_required",
                "its connector is newer than this meshy-dcc; update meshy-dcc",
                None,
            ),
        };
        Refusal::new(
            RefusalKind::Conflict,
            reason,
            format!(
                "{} ({}) cannot import: {message}",
                instance.dcc_type, instance.instance_short
            ),
        )
        .with_details(json!({"code": reason, "command": command}))
        .into()
    })
}

async fn resolve_live_instance(
    control: &DccControlPlane,
    requested_id: &str,
) -> anyhow::Result<ResolvedInstance> {
    let target = requested_id.trim();
    if target.len() < 4 {
        return Err(Refusal::new(
            RefusalKind::InvalidInput,
            "invalid_instance_id",
            "--instance-id must be a full UUID or unique prefix of at least 4 characters",
        )
        .into());
    }

    let listing = control.list_instances().await?;
    let instances = listing
        .get("instances")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let matches: Vec<ResolvedInstance> = instances
        .into_iter()
        .filter_map(|item| {
            let id = item.get("instance_id").and_then(Value::as_str)?.to_string();
            let short = item
                .get("instance_short")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| id.chars().take(8).collect());
            let dcc_type = item.get("dcc_type").and_then(Value::as_str)?.to_string();
            if id == target || short == target || id.starts_with(target) {
                let capabilities = item
                    .get("capabilities")
                    .filter(|value| value.is_object())
                    .or_else(|| item.pointer("/extras/capabilities"))
                    .cloned();
                Some(ResolvedInstance {
                    instance_id: id,
                    instance_short: short,
                    dcc_type,
                    capabilities,
                    source: item
                        .get("source")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    adapter_version: item
                        .get("adapter_version")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    registered_at: registered_at(&item),
                })
            } else {
                None
            }
        })
        .collect();

    match matches.as_slice() {
        [single] => Ok(single.clone()),
        [] => Err(Refusal::new(
            RefusalKind::NotFound,
            "instance_not_found",
            format!("no live DCC instance matches --instance-id '{target}'"),
        )
        .into()),
        many => Err(Refusal::new(
            RefusalKind::Conflict,
            "ambiguous_instance",
            format!(
                "--instance-id '{target}' matches {} live instances; provide a longer prefix or full UUID",
                many.len()
            ),
        )
        .into()),
    }
}

fn infer_format_from_path(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

#[cfg(any(test, feature = "meshy-cloud"))]
fn infer_format_from_path_str(path: &str) -> Option<String> {
    infer_format_from_path(Path::new(path))
}

/// The model format of a URL import: `--format`, else the URL's extension.
/// A `.zip` holds one model without saying which format, so it needs
/// `--format`.
#[cfg(any(test, feature = "meshy-cloud"))]
fn url_import_format(format: Option<String>, url_path: &str) -> Result<String, Refusal> {
    format
        .or_else(|| infer_format_from_path_str(url_path).filter(|ext| ext != "zip"))
        .ok_or_else(|| {
            Refusal::new(
                RefusalKind::InvalidInput,
                "missing_format",
                "the URL does not name the model format (a .zip holds one without saying which); \
                 pass --format <glb|fbx|obj|...>",
            )
        })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};

    use super::*;

    /// The error of `import --task-id` when Meshy has no such task, and what
    /// `get_account` answers is `account`.
    #[cfg(feature = "meshy-cloud")]
    async fn task_not_found_error(account: Value) -> anyhow::Error {
        let app = Router::new().route(
            "/mcp",
            post(move |Json(body): Json<Value>| async move {
                let result = if body["params"]["name"] == "get_account" {
                    account
                } else {
                    json!({"isError": true, "content": [{"type": "text", "text": "Task not found."}]})
                };
                Json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mcp_url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let home = tempfile::tempdir().unwrap();
        let store = TokenStore::new(home.path());
        let mut profile = CloudProfile::for_region(Region::Global);
        profile.mcp_resource = mcp_url;
        store
            .save(
                &serde_json::from_value(json!({
                    "region": "global",
                    "issuer": profile.oauth_issuer,
                    "mcp_resource": profile.mcp_resource,
                    "client_id": "meshy-dcc",
                    "access_token": "token",
                    "expires_at": 4_000_000_000_u64,
                    "updated_at": 0,
                }))
                .unwrap(),
            )
            .unwrap();
        let auth = AuthManager::new(store, profile)
            .unwrap()
            .without_env_api_key();
        let error = task_download_url(auth, "task-1", "glb", "blender")
            .await
            .unwrap_err();
        server.abort();
        error
    }

    /// The same answer covers another account's task and one only the API can
    /// read, so the error names the account and the way around.
    #[cfg(feature = "meshy-cloud")]
    #[tokio::test]
    async fn a_task_not_found_error_names_the_account() {
        use crate::presentation::output::error_envelope;

        let account = json!({"structuredContent": {"email": "artist@example.com", "tier": "pro"}});
        let error = error_envelope(&task_not_found_error(account).await).error;
        assert_eq!(error.code, "TASK_NOT_FOUND");
        assert_eq!(error.exit_code, 1);
        for part in [
            "'task-1'",
            "the signed-in Meshy account (artist@example.com)",
            "another account",
            "--path",
            "Task not found.",
        ] {
            assert!(error.message.contains(part), "{part}: {}", error.message);
        }

        // An account without an email is told by what is known of it.
        let no_email = json!({"structuredContent": {"tier": "free"}});
        let error = error_envelope(&task_not_found_error(no_email).await).error;
        assert!(
            error
                .message
                .contains("the signed-in Meshy account (no email, plan free) can"),
            "{}",
            error.message
        );

        // The account cannot be read: the error is still about the task.
        let refused = json!({"isError": true, "content": [{"type": "text", "text": "no"}]});
        let error = error_envelope(&task_not_found_error(refused).await).error;
        assert_eq!(error.code, "TASK_NOT_FOUND");
        assert!(
            error.message.contains("the signed-in Meshy account can"),
            "{}",
            error.message
        );
    }

    /// Two waits on one job: when one ends, the other still has the job
    /// cancelled on an interrupt.
    #[test]
    fn a_wait_that_ends_leaves_another_wait_on_the_job() {
        let mut waits = vec![
            "job-1".to_string(),
            "job-2".to_string(),
            "job-1".to_string(),
        ];
        forget_one(&mut waits, "job-1");
        assert_eq!(waits.iter().filter(|url| *url == "job-1").count(), 1);
        forget_one(&mut waits, "job-1");
        forget_one(&mut waits, "job-1");
        assert_eq!(waits, ["job-2"]);
    }

    /// An interrupt cancels every import the process waits for: the tests
    /// that interrupt run one at a time.
    static INTERRUPTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// An interrupt cancels the job the command waits for; once the wait is
    /// over there is nothing left to cancel.
    #[tokio::test]
    async fn an_interrupt_cancels_the_job_the_command_waits_for() {
        let _one_at_a_time = INTERRUPTS.lock().await;
        let cancels = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/admin/api/imports/import",
                post(|| async {
                    (
                        StatusCode::ACCEPTED,
                        Json(
                            json!({"job_id": "job-5", "status": "running", "stage": "downloading"}),
                        ),
                    )
                }),
            )
            .route(
                "/admin/api/imports/jobs/job-5",
                get(|State(cancels): State<Arc<AtomicUsize>>| async move {
                    if cancels.load(Ordering::SeqCst) == 0 {
                        Json(json!({
                            "job_id": "job-5", "status": "running",
                            "stage": "awaiting_account", "account_issue": "account_not_linked"
                        }))
                    } else {
                        Json(json!({
                            "job_id": "job-5", "status": "error", "stage": "awaiting_account",
                            "code": "cancelled", "message": "Cancelled by the user"
                        }))
                    }
                }),
            )
            .route(
                "/admin/api/imports/jobs/job-5/cancel",
                post(|State(cancels): State<Arc<AtomicUsize>>| async move {
                    cancels.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"job_id": "job-5", "status": "error", "code": "cancelled"}))
                }),
            )
            .with_state(cancels.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");
        let cancel_url = format!("{base}/admin/api/imports/jobs/job-5/cancel");

        let wait = tokio::spawn(async move {
            submit_and_poll_gateway_import(
                &base,
                GatewayImportRequest {
                    request_id: "r".to_string(),
                    dcc_type: "blender".to_string(),
                    instance_id: None,
                    source: GatewayImportSource::Ticket("mdt_test".to_string()),
                    name: None,
                    conflict_policy: None,
                },
            )
            .await
        });
        while !waiting_jobs().contains(&cancel_url) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel_waiting_imports().await;
        assert!(interrupted());
        let error = wait.await.unwrap().expect_err("cancelled");
        assert!(error.to_string().contains("(cancelled)"), "{error}");
        assert_eq!(cancels.load(Ordering::SeqCst), 1);
        assert!(!waiting_jobs().contains(&cancel_url));
        server.abort();
    }

    /// An interrupt while the gateway admits the import waits for the job
    /// it starts and cancels it: the job never goes on without the command.
    #[tokio::test]
    async fn an_interrupt_while_the_import_is_submitted_cancels_the_job_it_starts() {
        let _one_at_a_time = INTERRUPTS.lock().await;
        #[derive(Default)]
        struct Gateway {
            received: tokio::sync::Notify,
            answer: tokio::sync::Notify,
            cancels: AtomicUsize,
        }
        let gateway = Arc::new(Gateway::default());
        let app = Router::new()
            .route(
                "/admin/api/imports/import",
                post(|State(gateway): State<Arc<Gateway>>| async move {
                    gateway.received.notify_one();
                    gateway.answer.notified().await;
                    (
                        StatusCode::ACCEPTED,
                        Json(
                            json!({"job_id": "job-6", "status": "running", "stage": "downloading"}),
                        ),
                    )
                }),
            )
            .route(
                "/admin/api/imports/jobs/job-6",
                get(|State(gateway): State<Arc<Gateway>>| async move {
                    if gateway.cancels.load(Ordering::SeqCst) == 0 {
                        Json(json!({
                            "job_id": "job-6", "status": "running",
                            "stage": "awaiting_account", "account_issue": "account_not_linked"
                        }))
                    } else {
                        Json(json!({
                            "job_id": "job-6", "status": "error", "stage": "awaiting_account",
                            "code": "cancelled", "message": "Cancelled by the user"
                        }))
                    }
                }),
            )
            .route(
                "/admin/api/imports/jobs/job-6/cancel",
                post(|State(gateway): State<Arc<Gateway>>| async move {
                    gateway.cancels.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"job_id": "job-6", "status": "error", "code": "cancelled"}))
                }),
            )
            .with_state(gateway.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");

        let wait = tokio::spawn(async move {
            submit_and_poll_gateway_import(
                &base,
                GatewayImportRequest {
                    request_id: "r-6".to_string(),
                    dcc_type: "blender".to_string(),
                    instance_id: None,
                    source: GatewayImportSource::Ticket("mdt_test".to_string()),
                    name: None,
                    conflict_policy: None,
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(10), gateway.received.notified())
            .await
            .expect("the import was submitted");
        // The interrupt comes before the gateway's answer.
        let interrupt = tokio::spawn(cancel_waiting_imports());
        tokio::time::sleep(Duration::from_millis(100)).await;
        gateway.answer.notify_one();
        tokio::time::timeout(Duration::from_secs(10), interrupt)
            .await
            .expect("the interrupt ends")
            .unwrap();
        assert_eq!(gateway.cancels.load(Ordering::SeqCst), 1);
        let error = tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("the wait ends")
            .unwrap()
            .expect_err("cancelled");
        assert!(error.to_string().contains("(cancelled)"), "{error}");
        server.abort();
    }

    #[test]
    fn the_wait_for_an_account_says_why_and_how_to_go_on() {
        for (issue, why) in [
            ("account_not_linked", "not signed in"),
            ("account_reauth_required", "expired"),
            ("account_mismatch", "another Meshy account"),
        ] {
            let notice = account_wait_notice(issue);
            assert!(notice.contains(why), "{notice}");
            assert!(notice.contains("meshy-dcc auth login"), "{notice}");
            assert!(notice.contains("--region cn"), "{notice}");
            assert!(notice.contains("Ctrl-C"), "{notice}");
        }
    }

    #[tokio::test]
    async fn submit_and_poll_gateway_import_polls_until_ok() {
        let polls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/admin/api/imports/import",
                post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["dcc_type"], "substance3d_painter");
                    assert_eq!(body["format"], "glb");
                    assert_eq!(body["conflict_policy"], "ask");
                    (
                        StatusCode::ACCEPTED,
                        Json(json!({
                            "job_id": "job-77",
                            "request_id": body["request_id"],
                            "status": "running",
                            "stage": "downloading"
                        })),
                    )
                }),
            )
            .route(
                "/admin/api/imports/jobs/job-77",
                get(|State(polls): State<Arc<AtomicUsize>>| async move {
                    let n = polls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        Json(json!({
                            "job_id": "job-77",
                            "status": "running",
                            "stage": "importing"
                        }))
                    } else {
                        Json(json!({
                            "job_id": "job-77",
                            "status": "ok",
                            "instance_id": "inst-1234",
                            "readback": { "mesh_imported": true }
                        }))
                    }
                }),
            )
            .with_state(polls.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let result = submit_and_poll_gateway_import(
            &format!("http://{addr}"),
            GatewayImportRequest {
                request_id: "req-77".to_string(),
                dcc_type: "substance3d_painter".to_string(),
                instance_id: Some("inst-1234".to_string()),
                source: GatewayImportSource::Url {
                    url: "https://assets.meshy.ai/models/task-1/model.glb".to_string(),
                    format: "glb".to_string(),
                },
                name: Some("Hero".to_string()),
                conflict_policy: Some("ask".to_string()),
            },
        )
        .await
        .unwrap();

        assert_eq!(result["status"], "ok");
        assert_eq!(result["readback"]["mesh_imported"], true);
        assert_eq!(polls.load(Ordering::SeqCst), 2);
        server.abort();
    }

    /// The CLI's wait for the rest of a job stops while Meshy prepares the
    /// file. (On the paused clock, moved on in 1 ms steps so that the
    /// loopback answers arrive before the clock jumps to a request timeout.)
    #[tokio::test(start_paused = true)]
    async fn waiting_for_a_job_does_not_count_meshy_preparing_the_file() {
        wait_does_not_count("preparing").await;
    }

    /// Nor while the job waits for a Meshy account.
    #[tokio::test(start_paused = true)]
    async fn waiting_for_a_job_does_not_count_its_wait_for_an_account() {
        wait_does_not_count("awaiting_account").await;
    }

    /// A job in `paused_stage` for ten minutes, then downloading for good:
    /// the CLI gives up its wait for the rest of the job after the ten.
    async fn wait_does_not_count(paused_stage: &'static str) {
        let ticker = tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        let started = Instant::now();
        // Ten minutes in the paused stage, then downloading for good.
        let app = Router::new()
            .route(
                "/admin/api/imports/import",
                post(|| async {
                    (
                        StatusCode::ACCEPTED,
                        Json(
                            json!({"job_id": "job-9", "status": "running", "stage": "downloading"}),
                        ),
                    )
                }),
            )
            .route(
                "/admin/api/imports/jobs/job-9",
                get(move || async move {
                    let stage = if started.elapsed() < Duration::from_secs(600) {
                        paused_stage
                    } else {
                        "downloading"
                    };
                    Json(json!({"job_id": "job-9", "status": "running", "stage": stage}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let error = submit_and_poll_gateway_import(
            &format!("http://{addr}"),
            GatewayImportRequest {
                request_id: "req-9".to_string(),
                dcc_type: "blender".to_string(),
                instance_id: None,
                source: GatewayImportSource::Ticket("mdt_test".to_string()),
                name: None,
                conflict_policy: None,
            },
        )
        .await
        .unwrap_err();
        let waited = started.elapsed();
        assert!(error.to_string().contains("timed out"), "{error}");
        // Ten minutes in the paused stage, then the wait for the rest of the
        // job.
        assert!(
            waited >= Duration::from_secs(1710) && waited < Duration::from_secs(1720),
            "{waited:?}"
        );
        ticker.abort();
        server.abort();
    }

    /// The CLI waits as long as the gateway may run a job: a job that starts
    /// its host, retries a download past the old five minutes and imports
    /// ends as the gateway says, not with a timeout that would let the user
    /// send it again while it runs.
    #[tokio::test(start_paused = true)]
    async fn a_job_the_gateway_still_runs_is_waited_for() {
        let ticker = tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        let started = Instant::now();
        // Close to every limit of the gateway: 170 s starting the host,
        // 290 s downloading with retries, 590 s importing.
        let app = Router::new()
            .route(
                "/admin/api/imports/import",
                post(|| async {
                    (
                        StatusCode::ACCEPTED,
                        Json(json!({"job_id": "job-5", "status": "running", "stage": "launching_host"})),
                    )
                }),
            )
            .route(
                "/admin/api/imports/jobs/job-5",
                get(move || async move {
                    let elapsed = started.elapsed();
                    let stage = if elapsed < Duration::from_secs(170) {
                        "launching_host"
                    } else if elapsed < Duration::from_secs(460) {
                        "downloading"
                    } else if elapsed < Duration::from_secs(1050) {
                        "importing"
                    } else {
                        return Json(json!({
                            "job_id": "job-5", "status": "ok", "stage": "completed",
                            "readback": {"imported_nodes": ["Hero"], "imported_count": 1, "warnings": []},
                        }));
                    };
                    Json(json!({"job_id": "job-5", "status": "running", "stage": stage}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let result = submit_and_poll_gateway_import(
            &format!("http://{addr}"),
            GatewayImportRequest {
                request_id: "req-5".to_string(),
                dcc_type: "blender".to_string(),
                instance_id: None,
                source: GatewayImportSource::Url {
                    url: "https://assets.meshy.ai/models/1/hero.glb".to_string(),
                    format: "glb".to_string(),
                },
                name: None,
                conflict_policy: None,
            },
        )
        .await
        .unwrap_or_else(|error| panic!("after {:?}: {error}", started.elapsed()));
        assert_eq!(result["status"], "ok");
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_secs(1050) && waited < Duration::from_secs(1060),
            "{waited:?}"
        );
        ticker.abort();
        server.abort();
    }

    /// A job near every limit of the gateway that also waits six minutes
    /// for an account and six while Meshy prepares the file is waited for
    /// to its end: the rest of the job, the wait for an account and
    /// preparing each have their own limit.
    #[tokio::test(start_paused = true)]
    async fn a_job_that_waits_for_an_account_and_meshy_near_every_limit_is_waited_for() {
        let ticker = tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        let started = Instant::now();
        // 170 s starting the host, 280 s redeeming and downloading in three
        // spells, 110 s importing; 360 s for an account, 360 s preparing.
        let timeline: [(u64, &str); 7] = [
            (170, "launching_host"),
            (270, "downloading"),
            (630, "awaiting_account"),
            (780, "downloading"),
            (1140, "preparing"),
            (1170, "downloading"),
            (1280, "importing"),
        ];
        let app = Router::new()
            .route(
                "/admin/api/imports/import",
                post(|| async {
                    (
                        StatusCode::ACCEPTED,
                        Json(json!({"job_id": "job-7", "status": "running", "stage": "launching_host"})),
                    )
                }),
            )
            .route(
                "/admin/api/imports/jobs/job-7",
                get(move || async move {
                    let elapsed = started.elapsed();
                    let Some((_, stage)) = timeline
                        .iter()
                        .find(|(until, _)| elapsed < Duration::from_secs(*until))
                    else {
                        return Json(json!({
                            "job_id": "job-7", "status": "ok", "stage": "completed",
                            "readback": {"imported_nodes": ["Hero"], "imported_count": 1, "warnings": []},
                        }));
                    };
                    let mut job = json!({"job_id": "job-7", "status": "running", "stage": stage});
                    if *stage == "awaiting_account" {
                        job["account_issue"] = json!("account_not_linked");
                    }
                    Json(job)
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let result = submit_and_poll_gateway_import(
            &format!("http://{addr}"),
            GatewayImportRequest {
                request_id: "req-7".to_string(),
                dcc_type: "blender".to_string(),
                instance_id: None,
                source: GatewayImportSource::Ticket("mdt_test".to_string()),
                name: None,
                conflict_policy: None,
            },
        )
        .await
        .unwrap_or_else(|error| panic!("after {:?}: {error}", started.elapsed()));
        assert_eq!(result["status"], "ok");
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_secs(1280) && waited < Duration::from_secs(1290),
            "{waited:?}"
        );
        ticker.abort();
        server.abort();
    }

    /// A job that never ends still stops the wait, a little after the
    /// gateway's own limits.
    #[tokio::test(start_paused = true)]
    async fn a_job_that_never_ends_still_times_out() {
        let ticker = tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        let app = Router::new()
            .route(
                "/admin/api/imports/import",
                post(|| async {
                    (
                        StatusCode::ACCEPTED,
                        Json(
                            json!({"job_id": "job-6", "status": "running", "stage": "downloading"}),
                        ),
                    )
                }),
            )
            .route(
                "/admin/api/imports/jobs/job-6",
                get(|| async {
                    Json(json!({"job_id": "job-6", "status": "running", "stage": "downloading"}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let started = Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(3000),
            submit_and_poll_gateway_import(
                &format!("http://{addr}"),
                GatewayImportRequest {
                    request_id: "req-6".to_string(),
                    dcc_type: "blender".to_string(),
                    instance_id: None,
                    source: GatewayImportSource::Ticket("mdt_test".to_string()),
                    name: None,
                    conflict_policy: None,
                },
            ),
        )
        .await
        .expect("still waiting")
        .unwrap_err();
        let waited = started.elapsed();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(
            waited >= Duration::from_secs(1110) && waited < Duration::from_secs(1120),
            "{waited:?}"
        );
        ticker.abort();
        server.abort();
    }

    /// Meshy preparing the file and the wait for an account each stop the
    /// CLI's wait on their own ten minutes: one job may wait six minutes for
    /// an account and then six while Meshy prepares.
    #[test]
    fn each_stage_the_gateway_limits_has_its_own_limit() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut wait = JobWait::new(start);
        wait.saw(Some("downloading"), at(0));
        wait.saw(Some("awaiting_account"), at(10));
        wait.saw(Some("preparing"), at(370));
        assert_eq!(wait.over(at(729)), None);
        wait.saw(Some("downloading"), at(730));
        // The wait for the rest of the job runs on from where it stopped.
        assert_eq!(wait.over(at(1110 + 720 - 1)), None);
        assert_eq!(wait.over(at(1110 + 720)), Some(""));
    }

    /// The wait for an account counts across the job, as at the gateway:
    /// waiting again after Meshy prepared waits on what is left.
    #[test]
    fn the_wait_for_an_account_counts_across_the_job() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut wait = JobWait::new(start);
        wait.saw(Some("awaiting_account"), at(0));
        wait.saw(Some("preparing"), at(240));
        wait.saw(Some("awaiting_account"), at(720));
        // 240 s waited before, 630 s in all.
        assert_eq!(wait.over(at(720 + 390)), None);
        let why = wait.over(at(720 + 391)).unwrap();
        assert!(why.contains("Meshy account"), "{why}");
    }

    /// Preparing counts across the job, as at the gateway: its spells add
    /// up, also around a wait for an account, which does not count.
    #[test]
    fn preparing_counts_across_the_job() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        for between in ["downloading", "awaiting_account"] {
            let mut wait = JobWait::new(start);
            wait.saw(Some("preparing"), at(0));
            wait.saw(Some(between), at(480));
            wait.saw(Some("preparing"), at(540));
            assert_eq!(wait.over(at(540 + 150)), None, "{between}");
            let why = wait.over(at(540 + 151)).unwrap();
            assert!(why.contains("still preparing"), "{between}: {why}");
        }
    }

    /// The user is told why the job waits when it starts waiting, when the
    /// reason changes, and when it waits again after going on.
    #[test]
    fn the_wait_for_an_account_is_told_again_when_it_comes_back() {
        let job = |stage: &str, issue: Option<&str>| {
            let mut job = json!({"status": "running", "stage": stage});
            if let Some(issue) = issue {
                job["account_issue"] = json!(issue);
            }
            job
        };
        let mut notices = AccountWaitNotices::default();
        let told = |notices: &mut AccountWaitNotices, job: Value| notices.for_job(&job);
        let first = told(
            &mut notices,
            job("awaiting_account", Some("account_not_linked")),
        );
        assert!(first.unwrap().contains("not signed in"));
        assert_eq!(
            told(
                &mut notices,
                job("awaiting_account", Some("account_not_linked"))
            ),
            None
        );
        let changed = told(
            &mut notices,
            job("awaiting_account", Some("account_mismatch")),
        );
        assert!(changed.unwrap().contains("another Meshy account"));
        assert_eq!(told(&mut notices, job("downloading", None)), None);
        assert_eq!(told(&mut notices, job("preparing", None)), None);
        let again = told(
            &mut notices,
            job("awaiting_account", Some("account_mismatch")),
        );
        assert!(again.unwrap().contains("another Meshy account"));
    }

    /// A gateway that takes turns answering `preparing` for minutes and
    /// `awaiting_account` for a moment cannot keep the CLI waiting either:
    /// the spells of preparing add up to the ten minutes.
    #[tokio::test(start_paused = true)]
    async fn a_job_that_takes_turns_preparing_and_waiting_for_an_account_still_times_out() {
        let ticker = tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        // Answers `preparing` 100 times, `awaiting_account` twice, and again.
        // Turns are counted in answers and not in seconds: the CLI sees the
        // stage only when it asks, every half second.
        let polls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/admin/api/imports/import",
                post(|| async {
                    (
                        StatusCode::ACCEPTED,
                        Json(
                            json!({"job_id": "job-8", "status": "running", "stage": "downloading"}),
                        ),
                    )
                }),
            )
            .route(
                "/admin/api/imports/jobs/job-8",
                get(move |State(polls): State<Arc<AtomicUsize>>| async move {
                    let stage = if polls.fetch_add(1, Ordering::SeqCst) % 102 < 100 {
                        "preparing"
                    } else {
                        "awaiting_account"
                    };
                    Json(json!({"job_id": "job-8", "status": "running", "stage": stage}))
                }),
            )
            .with_state(Arc::clone(&polls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let started = Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(3000),
            submit_and_poll_gateway_import(
                &format!("http://{addr}"),
                GatewayImportRequest {
                    request_id: "req-8".to_string(),
                    dcc_type: "blender".to_string(),
                    instance_id: None,
                    source: GatewayImportSource::Ticket("mdt_test".to_string()),
                    name: None,
                    conflict_policy: None,
                },
            ),
        )
        .await
        .expect("still waiting")
        .unwrap_err();
        let waited = started.elapsed();
        assert!(error.to_string().contains("still preparing"), "{error}");
        // 630 s of preparing in all, and every turn of waiting on top: two
        // answers are at least a second apart from the next stage.
        let turns = polls.load(Ordering::SeqCst) / 102;
        assert!(turns >= 1, "never waited for an account");
        let waiting = Duration::from_secs(turns as u64);
        assert!(
            waited >= Duration::from_secs(630) + waiting && waited < Duration::from_secs(700),
            "{waited:?} with {turns} turns"
        );
        ticker.abort();
        server.abort();
    }

    /// A gateway that keeps answering `preparing` or `awaiting_account`, or
    /// nearly always does, cannot keep the CLI waiting: either stage stops
    /// the wait for about ten minutes at most, then the CLI says which.
    #[tokio::test(start_paused = true)]
    async fn a_job_that_never_stops_preparing_still_times_out() {
        let ticker = tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        // `downloading` for one answer in every `every` (0: never).
        for (name, stuck, why, every) in [
            ("always preparing", "preparing", "still preparing", 0),
            ("short breaks", "preparing", "still preparing", 20),
            (
                "always waiting",
                "awaiting_account",
                "still waiting for a Meshy account",
                0,
            ),
            (
                "short breaks",
                "awaiting_account",
                "still waiting for a Meshy account",
                20,
            ),
        ] {
            let polls = Arc::new(AtomicUsize::new(0));
            let app = Router::new()
                .route(
                    "/admin/api/imports/import",
                    post(|| async {
                        (
                            StatusCode::ACCEPTED,
                            Json(json!({"job_id": "job-9", "status": "running", "stage": "downloading"})),
                        )
                    }),
                )
                .route(
                    "/admin/api/imports/jobs/job-9",
                    get(move |State(polls): State<Arc<AtomicUsize>>| async move {
                        let n = polls.fetch_add(1, Ordering::SeqCst) + 1;
                        let stage = if every > 0 && n % every == 0 {
                            "downloading"
                        } else {
                            stuck
                        };
                        Json(json!({"job_id": "job-9", "status": "running", "stage": stage}))
                    }),
                )
                .with_state(polls);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let started = Instant::now();
            let outcome = tokio::time::timeout(
                Duration::from_secs(3000),
                submit_and_poll_gateway_import(
                    &format!("http://{addr}"),
                    GatewayImportRequest {
                        request_id: "req-9".to_string(),
                        dcc_type: "blender".to_string(),
                        instance_id: None,
                        source: GatewayImportSource::Ticket("mdt_test".to_string()),
                        name: None,
                        conflict_policy: None,
                    },
                ),
            )
            .await;
            let waited = started.elapsed();
            let error = outcome
                .unwrap_or_else(|_| panic!("{name}: still waiting after {waited:?}"))
                .unwrap_err();
            assert!(error.to_string().contains(why), "{name}: {error}");
            assert!(
                waited >= Duration::from_secs(630) && waited < Duration::from_secs(700),
                "{name}: {waited:?}"
            );
            server.abort();
        }
        ticker.abort();
    }

    /// A gateway started without `MESHY_DCC_WEBAPP_IMPORT` refuses website
    /// imports; the CLI's own imports still go through.
    #[test]
    fn a_zip_url_needs_the_model_format() {
        let refusal = url_import_format(None, "/models/1/hero.zip").unwrap_err();
        assert_eq!(refusal.reason, "missing_format");
        assert!(refusal.message.contains("--format"), "{}", refusal.message);
        assert_eq!(
            url_import_format(Some("fbx".into()), "/models/1/hero.zip").unwrap(),
            "fbx"
        );
        assert_eq!(
            url_import_format(None, "/models/1/hero.GLB").unwrap(),
            "glb"
        );
    }

    #[tokio::test]
    async fn imports_work_while_website_imports_are_off() {
        let refused = || async {
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "status": "error",
                    "code": "import_not_enabled",
                    "message": "Importing from the Meshy website is turned off."
                })),
            )
        };
        let app = Router::new()
            .route("/webapp/v1/import", post(refused))
            .route("/webapp/v1/jobs/{job_id}", get(refused))
            .route(
                "/admin/api/imports/import",
                post(
                    |headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                        // A program, not a browser page.
                        assert!(headers.get("origin").is_none());
                        assert!(headers.get("sec-fetch-site").is_none());
                        assert_eq!(body["instance_id"], "inst-1234");
                        (
                            StatusCode::ACCEPTED,
                            Json(json!({
                                "job_id": "job-1",
                                "request_id": body["request_id"],
                                "status": "running",
                                "stage": "downloading"
                            })),
                        )
                    },
                ),
            )
            .route(
                "/admin/api/imports/jobs/job-1",
                get(|| async {
                    Json(json!({
                        "job_id": "job-1",
                        "status": "ok",
                        "instance_id": "inst-1234",
                        "readback": { "imported_objects": ["Hero"] }
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let result = submit_and_poll_gateway_import(
            &format!("http://{addr}"),
            GatewayImportRequest {
                request_id: "req-1".to_string(),
                dcc_type: "blender".to_string(),
                instance_id: Some("inst-1234".to_string()),
                source: GatewayImportSource::Url {
                    url: "https://assets.meshy.ai/models/task-1/model.glb".to_string(),
                    format: "glb".to_string(),
                },
                name: Some("Hero".to_string()),
                conflict_policy: Some("ask".to_string()),
            },
        )
        .await
        .expect("imports through the gateway's local import routes");
        assert_eq!(result["status"], "ok");
        assert_eq!(result["readback"]["imported_objects"][0], "Hero");
        server.abort();
    }

    /// A gateway without the local import routes (management API off, or an
    /// older gateway) is reported as such, not as a missing adapter.
    #[tokio::test]
    async fn a_gateway_without_local_import_routes_is_reported_as_such() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, Router::new()).await;
        });

        let error = submit_and_poll_gateway_import(
            &format!("http://{addr}"),
            GatewayImportRequest {
                request_id: "req-1".to_string(),
                dcc_type: "blender".to_string(),
                instance_id: Some("inst-1234".to_string()),
                source: GatewayImportSource::Url {
                    url: "https://assets.meshy.ai/models/task-1/model.glb".to_string(),
                    format: "glb".to_string(),
                },
                name: None,
                conflict_policy: None,
            },
        )
        .await
        .expect_err("no import routes");
        let refusal = error.downcast_ref::<Refusal>().expect("a refusal");
        assert_eq!(refusal.reason, "import_unavailable");
        assert!(
            refusal.message.contains("management API"),
            "{}",
            refusal.message
        );
        server.abort();
    }

    #[test]
    fn an_unknown_import_warns_against_sending_again() {
        let text = failure_text(&json!({"code": "outcome_unknown"}), "Timed out");
        assert!(text.contains("may still be importing"));
        assert!(text.contains("check the scene"));
    }

    #[tokio::test]
    async fn failures_name_their_code_formats_and_fix() {
        let app = Router::new()
            .route(
                "/admin/api/imports/import",
                post(|Json(body): Json<Value>| async move {
                    if body["format"] == "fbx" {
                        return (StatusCode::ACCEPTED, Json(json!({"job_id": "starting"})));
                    }
                    if body["format"] == "obj" {
                        return (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            Json(json!({
                                "status": "error", "code": "unsupported_format",
                                "message": "Blender imports glb, fbx, not obj",
                                "retryable": true, "supported_formats": ["glb", "fbx"]
                            })),
                        );
                    }
                    (
                        StatusCode::ACCEPTED,
                        Json(json!({"job_id": "job-1", "request_id": "r", "status": "running", "stage": "launching_host"})),
                    )
                }),
            )
            .route(
                "/admin/api/imports/jobs/starting",
                get(|| async { Json(json!({
                    "status": "error", "code": "launch_timeout", "retryable": true,
                    "message": "Blender is still starting"
                })) }),
            )
            .route(
                "/admin/api/imports/jobs/job-1",
                get(|| async {
                    Json(json!({
                        "job_id": "job-1", "request_id": "r", "status": "error",
                        "stage": "launching_host", "duration_ms": 1,
                        "code": "adapter_upgrade_required",
                        "message": "the Blender connector does not declare scene import",
                        "retryable": false,
                        "command": "meshy-dcc install --dcc-type blender --execute"
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let request = |format: &str| GatewayImportRequest {
            request_id: "r".to_string(),
            dcc_type: "blender".to_string(),
            instance_id: None,
            source: GatewayImportSource::Url {
                url: "https://assets.meshy.ai/models/task-1/model.glb".to_string(),
                format: format.to_string(),
            },
            name: None,
            conflict_policy: None,
        };

        let error = submit_and_poll_gateway_import(&format!("http://{addr}"), request("obj"))
            .await
            .expect_err("unsupported format");
        let text = error.to_string();
        assert!(text.contains("(unsupported_format)"), "{text}");
        assert!(text.contains("supported formats: glb, fbx"), "{text}");

        let error = submit_and_poll_gateway_import(&format!("http://{addr}"), request("fbx"))
            .await
            .unwrap_err()
            .downcast::<Refusal>()
            .unwrap();
        assert_eq!(error.kind, RefusalKind::Unavailable);
        assert_eq!(error.reason, "launch_timeout");

        let error = submit_and_poll_gateway_import(&format!("http://{addr}"), request("glb"))
            .await
            .expect_err("connector too old");
        let text = error.to_string();
        assert!(text.contains("(adapter_upgrade_required)"), "{text}");
        assert!(
            text.contains("run `meshy-dcc install --dcc-type blender --execute`"),
            "{text}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn local_zip_archive_import_stages_primary_model_and_meshy_textures_without_cloud() {
        use std::io::Write as _;
        use std::sync::Mutex;

        use crate::application::gateway_profile::GatewayTarget;
        use crate::domain::rest::Endpoint;

        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("hero-bundle.zip");
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("hero.fbx", opts).unwrap();
            zip.write_all(b"fbx-payload").unwrap();
            zip.start_file("texture_albedo.png", opts).unwrap();
            zip.write_all(b"albedo").unwrap();
            zip.start_file("texture_normal.png", opts).unwrap();
            zip.write_all(b"normal").unwrap();
            zip.start_file("texture_roughness.png", opts).unwrap();
            zip.write_all(b"roughness").unwrap();
            zip.finish().unwrap();
        }

        let captured_call: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let captured_clone = Arc::clone(&captured_call);
        let app = Router::new()
            .route(
                "/v1/instances",
                get(|| async {
                    Json(json!({
                        "instances": [{
                            "instance_id": "11111111-2222-3333-4444-555555555555",
                            "dcc_type": "blender",
                            "capabilities": {
                                "scene_import": {
                                    "schema_version": 1,
                                    "supported": true,
                                    "skill": "blender_import_to_scene",
                                    "tool": "import_to_scene",
                                    "accepts_animation": true,
                                    "formats": ["glb", "fbx"]
                                }
                            }
                        }]
                    }))
                }),
            )
            .route(
                "/v1/load_skill",
                post(|| async { Json(json!({"loaded": true})) }),
            )
            .route(
                "/v1/dcc/blender/instances/11111111-2222-3333-4444-555555555555/call",
                post(
                    move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
                        let captured = Arc::clone(&captured_clone);
                        async move {
                            let req_id = headers
                                .get("x-request-id")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("req-local-zip")
                                .to_string();
                            assert!(
                                (295_000..300_000).contains(
                                    &body["meta"]["meshy-dcc/timeout_ms"].as_u64().unwrap()
                                )
                            );
                            let args = body["arguments"].clone();
                            // Verify staged primary file and extracted textures exist on disk during the call.
                            let variant = &args["descriptor"]["variants"][0];
                            let local_path = PathBuf::from(variant["local_path"].as_str().unwrap());
                            assert!(local_path.is_file(), "staged primary file must exist");
                            assert_eq!(variant["format"], "fbx");
                            let textures = &args["descriptor"]["extra"]["textures"];
                            for key in ["base_color", "normal", "roughness"] {
                                let tex = PathBuf::from(textures[key].as_str().unwrap());
                                assert!(tex.is_file(), "staged texture {key} must exist");
                            }
                            *captured.lock().unwrap() = Some(args);
                            (
                                [(
                                    axum::http::header::HeaderName::from_static("x-request-id"),
                                    req_id.clone(),
                                )],
                                Json(json!({
                                    "slug": "blender_import_to_scene__import_to_scene",
                                    "output": {
                                        "success": true,
                                        "message": "Imported",
                                        "context": {
                                            "success": true,
                                            "imported_nodes": ["HeroMesh"]
                                        }
                                    },
                                    "request_id": req_id
                                })),
                            )
                        }
                    },
                ),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base_url = format!("http://{addr}");
        let control = DccControlPlane::new(
            GatewayTarget::Remote {
                name: "test".to_string(),
                endpoint: Endpoint::new(&base_url),
            },
            Endpoint::new(&base_url),
            dir.path().to_path_buf(),
            true,
        )
        .with_auto_gateway_enabled(false);
        let result = run_cli_import(
            &base_url,
            &control,
            CliImportRequest {
                instance_id: "11111111".to_string(),
                source: ImportSource::Path {
                    path: archive_path,
                    format: Some("fbx".to_string()),
                    sibling_textures: false,
                },
                name: Some("Hero".to_string()),
                conflict_policy: "ask".to_string(),
                region: None,
            },
        )
        .await
        .expect("local zip archive import must succeed without meshy-cloud");

        assert_eq!(result["status"], "ok");
        assert_eq!(result["readback"]["imported_nodes"], json!(["HeroMesh"]));
        let captured = captured_call.lock().unwrap().clone().unwrap();
        // Staging directory is cleaned up after normal completion.
        let staged_primary = PathBuf::from(
            captured["descriptor"]["variants"][0]["local_path"]
                .as_str()
                .unwrap(),
        );
        assert!(
            !staged_primary.exists(),
            "staging directory should be removed after import completes"
        );
        server.abort();
    }

    /// `import --path` of a GLB into the one instance of a stand-in gateway.
    /// `rows` answers each listing by its number, `answer` the import call.
    /// Returns the outcome and how many listings it took.
    async fn import_glb(
        rows: impl Fn(usize) -> Value + Clone + Send + Sync + 'static,
        answer: Value,
    ) -> (anyhow::Result<Value>, usize) {
        use crate::application::gateway_profile::GatewayTarget;
        use crate::domain::rest::Endpoint;

        const ID: &str = "11111111-2222-3333-4444-555555555555";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Hero.glb");
        std::fs::write(&path, b"glb-payload").unwrap();
        let listed = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&listed);
        let app = Router::new()
            .route(
                "/v1/instances",
                get(move || async move {
                    let mut row = rows(count.fetch_add(1, Ordering::SeqCst));
                    row["instance_id"] = json!(ID);
                    row["dcc_type"] = json!("blender");
                    Json(json!({"instances": [row]}))
                }),
            )
            .route(
                "/v1/load_skill",
                post(|| async { Json(json!({"loaded": true})) }),
            )
            .route(
                &format!("/v1/dcc/blender/instances/{ID}/call"),
                post(move || async move {
                    Json(json!({"slug": "blender_import", "output": answer, "request_id": "r"}))
                }),
            )
            .layer(axum::middleware::from_fn(
                |request: axum::extract::Request, next: axum::middleware::Next| async {
                    let id = request.headers().get("x-request-id").cloned();
                    let mut response = next.run(request).await;
                    if let Some(id) = id {
                        response.headers_mut().insert("x-request-id", id);
                    }
                    response
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let control = DccControlPlane::new(
            GatewayTarget::Remote {
                name: "test".to_string(),
                endpoint: Endpoint::new(&base_url),
            },
            Endpoint::new(&base_url),
            dir.path().to_path_buf(),
            true,
        )
        .with_auto_gateway_enabled(false);
        let outcome = run_cli_import(
            &base_url,
            &control,
            CliImportRequest {
                instance_id: ID.to_string(),
                source: ImportSource::Path {
                    path,
                    format: None,
                    sibling_textures: false,
                },
                name: None,
                conflict_policy: "ask".to_string(),
                region: None,
            },
        )
        .await;
        server.abort();
        (outcome, listed.load(Ordering::SeqCst))
    }

    /// Unix seconds of a registration `age` seconds ago.
    fn registered(age: u64) -> Value {
        let at = SystemTime::now() - Duration::from_secs(age);
        json!(at.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs())
    }

    fn scene_import() -> Value {
        json!({"scene_import": {"skill": "s", "tool": "import_to_scene", "formats": ["glb"]}})
    }

    /// A connector declares its import on the heartbeat after it registers.
    #[tokio::test]
    async fn a_local_import_waits_for_a_connector_that_is_still_starting() {
        let at = registered(0);
        let rows = move |listing| match listing {
            0..=2 => json!({"registered_at": at}),
            _ => json!({"registered_at": at, "capabilities": scene_import()}),
        };
        let done = json!({"success": true, "imported_nodes": ["Hero"]});
        let (outcome, listings) = import_glb(rows, done).await;
        assert_eq!(outcome.unwrap()["status"], "ok");
        assert_eq!(listings, 4);
    }

    #[tokio::test]
    async fn a_local_import_does_not_wait_for_an_old_connector() {
        let refused = |outcome: anyhow::Result<Value>| {
            let error = outcome.unwrap_err();
            error.downcast_ref::<Refusal>().unwrap().reason
        };
        // Running for a while, or a gateway that does not say since when.
        for row in [
            json!({"adapter_version": "0.1.4", "registered_at": registered(0)}),
            json!({"source": "mdns", "adapter_version": "0.4.2", "registered_at": registered(11)}),
            json!({"registered_at": registered(11)}),
            json!({}),
        ] {
            let (outcome, listings) = import_glb(move |_| row.clone(), Value::Null).await;
            assert_eq!(refused(outcome), "adapter_upgrade_required");
            assert_eq!(listings, 1);
        }
    }

    #[tokio::test]
    async fn a_modern_connector_missing_its_declaration_can_be_retried() {
        let started = std::time::Instant::now();
        let at = registered(8);
        let row = move |_| json!({"registered_at": at, "adapter_version": "0.1.5"});
        let (outcome, listings) = import_glb(row, Value::Null).await;
        let error = outcome.unwrap_err().downcast::<Refusal>().unwrap();
        assert_eq!(error.kind, RefusalKind::Unavailable);
        assert_eq!(error.reason, "launch_timeout");
        assert!(error.message.contains("still starting"));
        assert!(listings > 1);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_registration_time_is_read_from_either_listing() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_712_345_678);
        let local = json!({"registered_at": serde_json::to_value(at).unwrap()});
        assert_eq!(registered_at(&local), Some(at));
        let gateway = json!({"registered_at": 1_712_345_678});
        assert_eq!(registered_at(&gateway), Some(at));
        assert_eq!(registered_at(&json!({"registered_at": null})), None);
        assert_eq!(registered_at(&json!({})), None);
    }

    #[tokio::test]
    async fn a_local_import_keeps_an_unknown_host_outcome() {
        let row = |_| json!({"capabilities": scene_import()});
        let answer = json!({"isError": true, "structuredContent": {
            "layer": "instance", "code": "OUTCOME_UNKNOWN", "message": "deadline passed"
        }});
        let (outcome, _) = import_glb(row, answer).await;
        let error = outcome.unwrap_err();
        assert!(
            error.to_string().contains("may still be importing"),
            "{error}"
        );
    }

    /// The connector's own code goes along; `code` and the reason stay what
    /// they were.
    #[tokio::test]
    async fn a_local_import_says_why_the_connector_failed() {
        let sentence = "This file has no model in it";
        for (answer, message, connector_code) in [
            (
                json!({"success": false, "message": sentence, "error": "unsupported_format"}),
                "This file has no model in it (unsupported_format)",
                json!("unsupported_format"),
            ),
            (
                json!({
                    "success": false, "message": "Failed", "error": "nothing_imported",
                    "context": {"success": false, "error_message": sentence},
                }),
                "This file has no model in it (nothing_imported)",
                json!("nothing_imported"),
            ),
            (
                json!({
                    "success": false, "message": "Failed", "error": "RuntimeError",
                    "context": {"success": false, "error_message": sentence},
                }),
                sentence,
                Value::Null,
            ),
        ] {
            let row = |_| json!({"capabilities": scene_import()});
            let (outcome, _) = import_glb(row, answer).await;
            let error = outcome.unwrap_err();
            let refusal = error.downcast_ref::<Refusal>().unwrap();
            assert_eq!(refusal.reason, "import_failed");
            assert_eq!(refusal.message, message);
            let details = refusal.details.as_ref().unwrap();
            assert_eq!(details["code"], "import_failed");
            assert_eq!(details["connector_code"], connector_code);
        }
    }

    #[tokio::test]
    async fn local_loose_file_import_only_attaches_matching_textures_on_request() {
        use std::sync::Mutex;

        use crate::application::gateway_profile::GatewayTarget;
        use crate::domain::rest::Endpoint;

        let dir = tempfile::tempdir().unwrap();
        let hero_path = dir.path().join("Hero.glb");
        let preview = dir.path().join("Hero.png");
        let crate_normal = dir.path().join("Crate_normal.png");
        let hero_normal = dir.path().join("Hero_normal.png");
        std::fs::write(&hero_path, b"glb-payload").unwrap();
        std::fs::write(&preview, b"thumbnail").unwrap();
        std::fs::write(&crate_normal, b"crate-normal").unwrap();
        std::fs::write(&hero_normal, b"hero-normal").unwrap();

        let captured_call: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let captured_clone = Arc::clone(&captured_call);
        let app = Router::new()
            .route(
                "/v1/instances",
                get(|| async {
                    Json(json!({
                        "instances": [{
                            "instance_id": "11111111-2222-3333-4444-555555555555",
                            "dcc_type": "blender",
                            "capabilities": {
                                "scene_import": {
                                    "schema_version": 1,
                                    "supported": true,
                                    "skill": "blender_import_to_scene",
                                    "tool": "import_to_scene",
                                    "formats": ["glb", "fbx"]
                                }
                            }
                        }]
                    }))
                }),
            )
            .route(
                "/v1/load_skill",
                post(|| async { Json(json!({"loaded": true})) }),
            )
            .route(
                "/v1/dcc/blender/instances/11111111-2222-3333-4444-555555555555/call",
                post(
                    move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
                        let captured = Arc::clone(&captured_clone);
                        async move {
                            let req_id = headers
                                .get("x-request-id")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("req-local-loose")
                                .to_string();
                            *captured.lock().unwrap() = Some(body["arguments"].clone());
                            (
                                [(
                                    axum::http::header::HeaderName::from_static("x-request-id"),
                                    req_id.clone(),
                                )],
                                Json(json!({
                                    "slug": "blender_import_to_scene__import_to_scene",
                                    "output": {
                                        "success": true,
                                        "message": "Imported",
                                        "context": {
                                            "success": true,
                                            "imported_nodes": ["HeroMesh"]
                                        }
                                    },
                                    "request_id": req_id
                                })),
                            )
                        }
                    },
                ),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base_url = format!("http://{addr}");
        let control = DccControlPlane::new(
            GatewayTarget::Remote {
                name: "test".to_string(),
                endpoint: Endpoint::new(&base_url),
            },
            Endpoint::new(&base_url),
            dir.path().to_path_buf(),
            true,
        )
        .with_auto_gateway_enabled(false);

        let request = |sibling_textures| CliImportRequest {
            instance_id: "11111111".to_string(),
            source: ImportSource::Path {
                path: hero_path.clone(),
                format: None,
                sibling_textures,
            },
            name: None,
            conflict_policy: "ask".to_string(),
            region: None,
        };
        let result = run_cli_import(&base_url, &control, request(false))
            .await
            .expect("loose local import should succeed");
        assert_eq!(result["status"], "ok");
        let captured = captured_call.lock().unwrap().take().unwrap();
        assert_eq!(captured["material_mode"], "as_authored");
        assert_eq!(captured["descriptor"]["variants"][0]["format"], "glb");
        assert!(
            captured["descriptor"]["extra"].get("textures").is_none(),
            "a preview or nearby channel map must not override native materials: {captured}"
        );

        let result = run_cli_import(&base_url, &control, request(true))
            .await
            .expect("loose local import with sibling textures should succeed");
        assert_eq!(result["status"], "ok");
        let captured = captured_call.lock().unwrap().take().unwrap();
        // Hosts get the plain spelling of each canonical path (Windows drops
        // the `\\?\` prefix canonicalize adds).
        let delivered = |path: &std::path::Path| {
            let canonical = path.canonicalize().unwrap();
            let delivered = meshy_dcc_models::import_params::host_delivery_path(&canonical)
                .to_string_lossy()
                .into_owned();
            assert!(!delivered.starts_with(r"\\?\"), "{delivered}");
            delivered
        };
        assert_eq!(
            captured["descriptor"]["variants"][0]["local_path"],
            delivered(&hero_path)
        );
        assert_eq!(
            captured["descriptor"]["extra"]["textures"],
            json!({
                "base_color": delivered(&preview),
                "normal": delivered(&hero_normal),
            })
        );

        // The same file named with forward slashes reaches the host the same way.
        let forward = PathBuf::from(hero_path.to_string_lossy().replace('\\', "/"));
        let result = run_cli_import(
            &base_url,
            &control,
            CliImportRequest {
                source: ImportSource::Path {
                    path: forward,
                    format: None,
                    sibling_textures: true,
                },
                ..request(true)
            },
        )
        .await
        .expect("loose local import named with forward slashes should succeed");
        assert_eq!(result["status"], "ok");
        let forward_captured = captured_call.lock().unwrap().take().unwrap();
        assert_eq!(forward_captured["descriptor"], captured["descriptor"]);
        server.abort();
    }

    #[cfg(not(feature = "meshy-cloud"))]
    #[tokio::test]
    async fn cloud_url_and_task_imports_refuse_cleanly_without_meshy_cloud() {
        use crate::application::gateway_profile::GatewayTarget;
        use crate::domain::rest::Endpoint;

        // No gateway and no live DCC instance at all — feature_disabled must
        // refuse before resolving any live target.
        let dir = tempfile::tempdir().unwrap();
        let base_url = "http://127.0.0.1:9".to_string();
        let control = DccControlPlane::new(
            GatewayTarget::Remote {
                name: "test".to_string(),
                endpoint: Endpoint::new(&base_url),
            },
            Endpoint::new(&base_url),
            dir.path().to_path_buf(),
            true,
        )
        .with_auto_gateway_enabled(false);

        let url_err = run_cli_import(
            &base_url,
            &control,
            CliImportRequest {
                instance_id: "11111111".to_string(),
                source: ImportSource::Url {
                    url: "https://assets.meshy.ai/models/1/hero.glb".to_string(),
                    format: Some("glb".to_string()),
                },
                name: None,
                conflict_policy: "ask".to_string(),
                region: None,
            },
        )
        .await
        .expect_err("url import should refuse without meshy-cloud");
        let refusal = url_err
            .downcast_ref::<Refusal>()
            .expect("structured refusal");
        assert_eq!(refusal.reason, "feature_disabled");
        assert!(
            refusal.message.contains("meshy-cloud"),
            "{}",
            refusal.message
        );

        let task_err = run_cli_import(
            &base_url,
            &control,
            CliImportRequest {
                instance_id: "11111111".to_string(),
                source: ImportSource::TaskId {
                    task_id: "task-1".to_string(),
                    format: "glb".to_string(),
                },
                name: None,
                conflict_policy: "ask".to_string(),
                region: None,
            },
        )
        .await
        .expect_err("task import should refuse without meshy-cloud");
        let refusal = task_err
            .downcast_ref::<Refusal>()
            .expect("structured refusal");
        assert_eq!(refusal.reason, "feature_disabled");
        assert!(
            refusal.message.contains("meshy-cloud"),
            "{}",
            refusal.message
        );
    }
}
