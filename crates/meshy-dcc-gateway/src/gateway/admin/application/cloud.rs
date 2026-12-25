//! Cloud OAuth 2.1 status/login, Hosted MCP Meshy Library, and local
//! `meshy-dcc://import` confirmation queue endpoints for `meshy-dcc ui`.
//!
//! Security guarantees:
//! - Mounted strictly behind `local_only` (loopback peers only).
//! - Every route here (Meshy account status, sign-in, sign-out, library and
//!   download links; listing, queueing, confirming and dismissing link
//!   imports) accepts a browser request only from the gateway's own pages
//!   ([`own_page_only`]), whatever `MESHY_DCC_GATEWAY_ALLOWED_ORIGINS` or
//!   `MESHY_DCC_GATEWAY_ALLOWED_HOSTS` allow.
//! - Never returns OAuth access tokens, refresh tokens, API keys, or PKCE verifiers.
//! - Re-validates every Hosted MCP `download_model` URL against
//!   `meshy_dcc_cloud::validate_meshy_cdn_url`.
//! - Lists queued `meshy-dcc://import` links without their import tickets: a
//!   ticket leaves only in the import request the confirmation hands back.
//!   A link names no format (Meshy picks one when the ticket is redeemed),
//!   and the confirmation card, not the link, chooses the instance and how
//!   to open a project.

use std::collections::VecDeque;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use meshy_dcc_cloud::import_params::is_import_ticket;
use meshy_dcc_cloud::import_params::{
    ALLOWED_CONFLICT_POLICIES, MAX_IDENTIFIER_LEN, is_format, is_identifier, is_printable_text,
    is_safe_name,
};
use meshy_dcc_cloud::{
    AuthStatus, CloudError, CredentialSource, HostedMcpClient, Region, TOOL_ERROR_CODE,
    dcc_type_to_consumer, validate_meshy_cdn_url,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::gateway::admin::state::AdminState;
use crate::gateway::import::{ImportService, scrub_message};
pub(crate) use crate::gateway::origin_guard::from_own_page;
pub use crate::gateway::origin_guard::own_page_only;

/// Maximum number of pending `meshy-dcc://import` items retained in memory.
const MAX_PENDING_IMPORTS: usize = 32;

/// Expiration window for unconfirmed pending imports (15 minutes, as long as
/// the import ticket lives).
const PENDING_IMPORT_TTL_SECS: u64 = 15 * 60;

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn error_response(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "ok": false,
            "error": code,
            "message": message.into(),
        })),
    )
        .into_response()
}

fn validate_optional_name(name: Option<String>) -> Result<Option<String>, String> {
    let Some(raw) = name else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !is_safe_name(trimmed) {
        return Err("name must not contain path separators or traversal sequences".to_string());
    }
    Ok(Some(trimmed.to_string()))
}

/// Lifecycle state of a queued `meshy-dcc://import` confirmation item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingImportStatus {
    Pending,
    Confirmed,
    Dismissed,
}

/// Validated `meshy-dcc://import` item awaiting local user confirmation in `meshy-dcc ui`.
///
/// The import ticket is never serialized (the list does not return it) and
/// the custom [`fmt::Debug`] implementation redacts it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingImportItem {
    pub id: String,
    /// The link's own request ID: reopening the link finds this item by it.
    /// It never names an import: each attempt gets its own (see
    /// `attempt_request_id`).
    pub request_id: String,
    /// Request ID of the current import attempt, once a confirmation
    /// started one.
    #[serde(skip)]
    pub attempt_request_id: Option<String>,
    pub dcc_type: String,
    #[serde(skip)]
    ticket: String,
    /// The website's region: sign in there before confirming.
    pub region: Region,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub created_at_unix: u64,
    pub expires_at_unix: u64,
    pub status: PendingImportStatus,
}

impl fmt::Debug for PendingImportItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingImportItem")
            .field("id", &self.id)
            .field("request_id", &self.request_id)
            .field("attempt_request_id", &self.attempt_request_id)
            .field("dcc_type", &self.dcc_type)
            .field("ticket", &"[REDACTED]")
            .field("region", &self.region)
            .field("name", &self.name)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// Request payload for `POST /admin/api/pending-imports`: the parameters of
/// a `meshy-dcc://import?v=2` link. Other fields are ignored, among them
/// what earlier links carried (`format`, `conflict_policy`, `instance_id`,
/// `animation`).
///
/// The custom [`fmt::Debug`] implementation redacts the ticket.
#[derive(Clone, Deserialize)]
pub struct EnqueuePendingImportBody {
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(alias = "dcc")]
    pub dcc_type: String,
    #[serde(default)]
    pub ticket: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

impl fmt::Debug for EnqueuePendingImportBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnqueuePendingImportBody")
            .field("dcc_type", &self.dcc_type)
            .field("ticket", &self.ticket.as_ref().map(|_| "[REDACTED]"))
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

/// The attempt a confirmation uses (see
/// [`PendingImportStore::confirm_attempt`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfirmedAttempt {
    pub request_id: String,
    /// The job the attempt already started: follow it instead of submitting.
    pub job_id: Option<String>,
}

/// Why [`PendingImportStore::confirm_attempt`] gave no attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfirmRefusal {
    NotFound,
    /// The link's window closed: it is kept only to follow the import it
    /// started, and its ticket starts no other.
    Expired,
}

/// Why [`PendingImportStore::dismiss`] kept a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DismissRefusal {
    NotFound,
    /// Its current attempt's import has not ended.
    ImportUnsettled,
}

/// Bounded in-memory queue for pending `meshy-dcc://import` confirmations.
#[derive(Debug, Default)]
pub struct PendingImportStore {
    items: Mutex<VecDeque<PendingImportItem>>,
}

impl PendingImportStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn has_unconfirmed(&self) -> bool {
        let now = now_unix_secs();
        self.items
            .lock()
            .iter()
            .any(|item| item.expires_at_unix > now && item.status == PendingImportStatus::Pending)
    }

    /// Validate and enqueue a `meshy-dcc://import` payload. `imports` runs
    /// the links' imports (see [`prune_expired`]).
    pub fn enqueue(
        &self,
        body: EnqueuePendingImportBody,
        imports: &ImportService,
    ) -> Result<PendingImportItem, (String, String)> {
        let dcc_type = body.dcc_type.trim().to_ascii_lowercase();
        if !is_identifier(&dcc_type, MAX_IDENTIFIER_LEN) {
            return Err((
                "invalid_dcc_type".to_string(),
                "dcc_type is required and must be a valid identifier".to_string(),
            ));
        }

        // The ticket is never echoed back.
        let ticket = body
            .ticket
            .filter(|ticket| is_import_ticket(ticket))
            .ok_or_else(|| {
                (
                    "invalid_ticket".to_string(),
                    "ticket is required and must be a Meshy import ticket".to_string(),
                )
            })?;

        let region = body
            .region
            .as_deref()
            .and_then(Region::parse_exact)
            .ok_or_else(|| {
                (
                    "invalid_region".to_string(),
                    "region must be 'global' or 'cn'".to_string(),
                )
            })?;

        let name =
            validate_optional_name(body.name).map_err(|msg| ("invalid_name".to_string(), msg))?;

        let request_id = body
            .request_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && is_printable_text(s))
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        let now = now_unix_secs();
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now, imports);

        // Deduplicate active pending requests with the same request_id. A link
        // kept past its window (see `prune_expired`) answers only the same
        // link opened again; another ticket is a new link.
        if let Some(existing) = guard.iter().find(|item| {
            item.request_id == request_id
                && item.status == PendingImportStatus::Pending
                && (item.expires_at_unix > now || item.ticket == ticket)
        }) {
            return Ok(existing.clone());
        }

        while guard.len() >= MAX_PENDING_IMPORTS {
            guard.pop_front();
        }

        let item = PendingImportItem {
            id: Uuid::new_v4().to_string(),
            request_id,
            attempt_request_id: None,
            dcc_type,
            ticket,
            region,
            name,
            created_at_unix: now,
            expires_at_unix: now.saturating_add(PENDING_IMPORT_TTL_SECS),
            status: PendingImportStatus::Pending,
        };
        guard.push_back(item.clone());
        Ok(item)
    }

    /// Return all active unconfirmed items (newest first).
    #[must_use]
    pub fn list_pending(&self, imports: &ImportService) -> Vec<PendingImportItem> {
        let now = now_unix_secs();
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now, imports);
        guard
            .iter()
            .rev()
            .filter(|item| item.status == PendingImportStatus::Pending)
            .cloned()
            .collect()
    }

    /// Look up one active item by ID.
    #[must_use]
    pub fn get(&self, id: &str, imports: &ImportService) -> Option<PendingImportItem> {
        let now = now_unix_secs();
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now, imports);
        guard.iter().find(|item| item.id == id).cloned()
    }

    /// Mark an item confirmed or dismissed.
    pub fn set_status(
        &self,
        id: &str,
        status: PendingImportStatus,
        imports: &ImportService,
    ) -> Option<PendingImportItem> {
        let now = now_unix_secs();
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now, imports);
        let item = guard.iter_mut().find(|item| item.id == id)?;
        item.status = status;
        Some(item.clone())
    }

    /// The import attempt a confirmation of link `id` uses. The first
    /// confirmation, and one asking for `new_attempt` once the current
    /// attempt's import has ended, start an attempt with a new request ID;
    /// later confirmations return it, so a reloaded page finds that
    /// attempt's job. While the current attempt's import has not ended (see
    /// [`ImportService::import_unsettled`]) it stays current, as a new
    /// attempt would hide it. The link keeps its own request ID, so
    /// reopening it finds this item.
    ///
    /// An attempt without a job yet is handed to the page to submit (see
    /// [`ImportService::expect_submission`]), so the link stays until that
    /// import has a job or none. Only a link whose confirmation window is
    /// open starts or hands out an import. One lock covers the choice and
    /// the hand-out, so a dismissal cannot come between them.
    pub(crate) fn confirm_attempt(
        &self,
        id: &str,
        new_attempt: bool,
        imports: &ImportService,
    ) -> Result<ConfirmedAttempt, ConfirmRefusal> {
        let now = now_unix_secs();
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now, imports);
        let item = guard
            .iter_mut()
            .find(|item| item.id == id && item.status == PendingImportStatus::Pending)
            .ok_or(ConfirmRefusal::NotFound)?;
        // A link kept past its window only shows the import it started.
        let open = item.expires_at_unix > now;
        if new_attempt && !open {
            return Err(ConfirmRefusal::Expired);
        }
        let current = item
            .attempt_request_id
            .clone()
            .filter(|request_id| !new_attempt || imports.import_unsettled(request_id));
        let request_id = match current {
            Some(request_id) => request_id,
            None if open => {
                let request_id = Uuid::new_v4().to_string();
                item.attempt_request_id = Some(request_id.clone());
                request_id
            }
            None => return Err(ConfirmRefusal::Expired),
        };
        let job_id = imports.job_id_for_request(&request_id);
        if job_id.is_none() {
            if !open {
                return Err(ConfirmRefusal::Expired);
            }
            imports.expect_submission(&request_id);
        }
        Ok(ConfirmedAttempt { request_id, job_id })
    }

    /// Dismiss link `id`, unless its current attempt's import has not ended
    /// (see [`ImportService::import_unsettled`]). One lock covers the check
    /// and the dismissal, so a confirmation cannot hand the attempt out
    /// between them.
    pub(crate) fn dismiss(
        &self,
        id: &str,
        imports: &ImportService,
    ) -> Result<PendingImportItem, DismissRefusal> {
        let now = now_unix_secs();
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now, imports);
        let item = guard
            .iter_mut()
            .find(|item| item.id == id)
            .ok_or(DismissRefusal::NotFound)?;
        if item
            .attempt_request_id
            .as_deref()
            .is_some_and(|request_id| imports.import_unsettled(request_id))
        {
            return Err(DismissRefusal::ImportUnsettled);
        }
        let declined =
            item.status == PendingImportStatus::Pending && item.attempt_request_id.is_none();
        item.status = PendingImportStatus::Dismissed;
        let item = item.clone();
        drop(guard);
        if declined {
            crate::gateway::import::notify_local(crate::gateway::import::ImportEvent::Dismissed {
                dcc: &item.dcc_type,
            });
        }
        Ok(item)
    }
}

#[cfg(test)]
impl PendingImportStore {
    /// Close the confirmation window of `id` at the start of the second
    /// `secs_ago` seconds ago. Returns that Unix second.
    pub(crate) fn expire(&self, id: &str, secs_ago: u64) -> u64 {
        let expires_at = now_unix_secs().saturating_sub(secs_ago);
        let mut guard = self.items.lock();
        if let Some(item) = guard.iter_mut().find(|item| item.id == id) {
            item.expires_at_unix = expires_at;
        }
        expires_at
    }
}

/// Drop the links that were confirmed, dismissed, or whose confirmation
/// window closed. The window limits starting an import, not following it: a
/// link whose current attempt's import in `imports` still ran when the
/// window closed, or may still start (a page is submitting it), stays, so
/// the page can follow that import, also after a reload, and show how it
/// ended. It starts no new attempt.
fn prune_expired(items: &mut VecDeque<PendingImportItem>, now: u64, imports: &ImportService) {
    items.retain(|item| {
        item.status == PendingImportStatus::Pending
            && (item.expires_at_unix > now
                || item
                    .attempt_request_id
                    .as_deref()
                    .is_some_and(|request_id| {
                        imports.job_ran_at(request_id, item.expires_at_unix)
                            || imports.import_unsettled(request_id)
                    }))
    });
}

// The error is the response the handler returns at once.
#[allow(clippy::result_large_err)]
fn build_mcp_client(
    state: &AdminState,
    region_override: Option<Region>,
    session: Option<String>,
) -> Result<HostedMcpClient, Response> {
    let config = state.account.config();
    let region = region_override
        .or_else(|| {
            config
                .token_store()
                .load()
                .ok()
                .flatten()
                .map(|stored| stored.region())
        })
        .unwrap_or(Region::Global);
    let auth = config.auth_manager(region).map_err(|err| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "cloud_init_failed",
            format!("failed to initialize Meshy cloud client: {err}"),
        )
    })?;
    // The library shows the account `/auth/status` reports: the Meshy sign-in
    // when there is one, `MESHY_API_KEY` only without one.
    Ok(HostedMcpClient::new(Arc::new(auth.preferring_sign_in())).for_session(session))
}

/// Which library call failed: a tool error means different things.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LibraryCall {
    List,
    Download,
}

/// What the page is told about a failed cloud call: a code it has words for,
/// and those words in English. Never what the server said, or where it is.
fn cloud_failure(err: &CloudError, call: LibraryCall) -> (StatusCode, &'static str, String) {
    const UNAVAILABLE: (StatusCode, &str, &str) = (
        StatusCode::BAD_GATEWAY,
        "cloud_unavailable",
        "Meshy had a problem. Try again in a few minutes.",
    );
    const REFUSED: (StatusCode, &str, &str) = (
        StatusCode::BAD_GATEWAY,
        "cloud_request_refused",
        "Meshy did not accept this request. Update Meshy DCC Core and try again.",
    );
    const NOT_SIGNED_IN: (StatusCode, &str, &str) = (
        StatusCode::UNAUTHORIZED,
        "not_signed_in",
        "Not signed in to Meshy, or the sign-in is no longer valid. Sign in again.",
    );
    let (status, code, message) = match err {
        CloudError::NotSignedIn | CloudError::MissingRefreshToken | CloudError::ReauthRequired => {
            NOT_SIGNED_IN
        }
        // The token endpoint refused the refresh token (expired or revoked):
        // the session cannot be renewed, so the user has to sign in again.
        CloudError::OAuthProtocol { error, .. } if error == "invalid_grant" => NOT_SIGNED_IN,
        CloudError::HttpStatus { status: 401, .. } => NOT_SIGNED_IN,
        CloudError::AccountChanged => (
            StatusCode::CONFLICT,
            "account_changed",
            "The Meshy account changed. Refresh the list, then try again.",
        ),
        // Written here, before anything was sent.
        CloudError::InvalidAssetFilter(message) => {
            return (StatusCode::BAD_REQUEST, "invalid_filter", message.clone());
        }
        CloudError::HttpStatus { status: 429, .. } => (
            StatusCode::TOO_MANY_REQUESTS,
            "cloud_rate_limited",
            "Too many requests to Meshy. Wait a minute, then try again.",
        ),
        CloudError::HttpStatus { status: 400, .. } => REFUSED,
        // JSON-RPC: no such method, no such tool or invalid parameters.
        CloudError::McpRpc {
            code: -32601 | -32602,
            ..
        } => REFUSED,
        CloudError::McpRpc { code, message } if *code == TOOL_ERROR_CODE => {
            tool_failure(message, call, REFUSED, UNAVAILABLE)
        }
        CloudError::DisallowedCdnUrl(_) => (
            StatusCode::BAD_GATEWAY,
            "disallowed_download_url",
            "Meshy sent a download link this version does not accept. Update Meshy DCC Core and try again.",
        ),
        CloudError::Http(err) if !err.is_decode() && !err.is_body() => (
            StatusCode::BAD_GATEWAY,
            "cloud_unreachable",
            "Cannot reach Meshy. Check the internet connection or proxy, then try again.",
        ),
        CloudError::Io(_) | CloudError::Json(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "sign_in_unreadable",
            "Could not read the Meshy sign-in saved on this computer. Sign in again.",
        ),
        _ => UNAVAILABLE,
    };
    (status, code, message.to_string())
}

type Failure = (StatusCode, &'static str, &'static str);

/// [`cloud_failure`] for a tool that answered with an error. The errors a
/// user can act on are told apart by the text the tools give them.
fn tool_failure(
    message: &str,
    call: LibraryCall,
    refused: Failure,
    unavailable: Failure,
) -> Failure {
    // The tool's input schema refused the arguments: Hosted MCP's definition
    // has moved on from this build.
    if message.starts_with("validating ") {
        refused
    } else if message.starts_with("scope_not_granted") {
        (
            StatusCode::FORBIDDEN,
            "api_key_permissions",
            "This API key lacks permissions. Use a key with every permission, or sign in to Meshy.",
        )
    } else if message.contains("account is banned") {
        (
            StatusCode::FORBIDDEN,
            "account_blocked",
            "This Meshy account cannot be used. Contact Meshy support.",
        )
    } else if call == LibraryCall::List || message.contains("temporarily unavailable") {
        unavailable
    } else if message.starts_with("Task not found") {
        (
            StatusCode::NOT_FOUND,
            "task_not_found",
            "This model is no longer in the library. Refresh the list.",
        )
    } else {
        (
            StatusCode::BAD_GATEWAY,
            "download_refused",
            "Meshy did not allow this download. Check your plan and its download limit on the Meshy website.",
        )
    }
}

/// Answer a failed cloud call ([`cloud_failure`]) and log what it was, with
/// links, tokens and paths taken out.
fn map_cloud_error(err: CloudError, call: LibraryCall) -> Response {
    let (status, code, message) = cloud_failure(&err, call);
    tracing::warn!(code, detail = %scrub_message(&err.to_string()), "a Meshy cloud call failed");
    error_response(status, code, message)
}

/// `GET /admin/api/cloud/auth/status`
///
/// Returns public-safe sign-in metadata (never exposes tokens or local secret
/// paths). The Meshy account sign-in comes first; `MESHY_API_KEY` is reported
/// (`source: "env_api_key"`) only without one. `reauth_required` says Meshy
/// refused the stored sign-in and the user has to connect again;
/// `refresh_failed` that the last attempt to renew the stored sign-in failed
/// (the page keeps the sign-in: its next cloud call tries again).
/// `session` names the sign-in or key without telling anything about it, and
/// changes whenever another one takes its place.
/// `link_pending` says a sign-in waits for the browser; `link_error` why the
/// last one ended without signing in.
pub async fn handle_cloud_auth_status(State(state): State<AdminState>) -> Response {
    let link = state.account.view();
    let config = state.account.config();
    let store = config.token_store();
    let oauth = store.status(false);
    let status = match oauth {
        Ok(oauth) if oauth.signed_in || config.disable_env_api_key => Ok(oauth),
        oauth => match store.status(true) {
            Ok(env) if env.source == Some(CredentialSource::EnvApiKey) => Ok(AuthStatus {
                reauth_required: oauth.as_ref().is_ok_and(|oauth| oauth.reauth_required),
                ..env
            }),
            _ => oauth,
        },
    };
    match status {
        Ok(status) => Json(json!({
            "ok": true,
            "signed_in": status.signed_in,
            "source": status.source,
            "region": status.region,
            "issuer": status.issuer,
            "mcp_resource": status.mcp_resource,
            "expires_at": status.expires_at,
            "expires_in_secs": status.expires_in_secs,
            "expired": status.expired,
            "has_refresh_token": status.has_refresh_token,
            "generation": status.generation,
            "session": status.session,
            "reauth_required": status.reauth_required,
            "refresh_failed": status.refresh_failed,
            "link_pending": link.link_pending,
            "link_error": link.link_error,
        }))
        .into_response(),
        Err(err) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "auth_status_failed",
            format!("could not read cloud auth status: {err}"),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct CloudLoginBody {
    #[serde(default)]
    pub region: Option<String>,
}

/// `POST /admin/api/cloud/auth/login`
///
/// Starts a browser sign-in (Authorization Code + PKCE on a loopback
/// callback) without waiting for the network, and returns the authorization
/// URL so the UI can open it and poll `/admin/api/cloud/auth/status`. It
/// shares the gateway's sign-in table with the website's account connection:
/// a sign-in already waiting for the same region is handed out again.
pub async fn handle_cloud_auth_login(
    State(state): State<AdminState>,
    body: Option<Json<CloudLoginBody>>,
) -> Response {
    let region_raw = body
        .and_then(|Json(b)| b.region)
        .unwrap_or_else(|| "global".to_string());
    let region = match Region::from_str(&region_raw) {
        Ok(r) => r,
        Err(err) => {
            return error_response(StatusCode::BAD_REQUEST, "invalid_region", err.to_string());
        }
    };

    let authorize_url = match state.account.start_link(region).await {
        Ok(start) => state.account.authorize_url(region, &start.params),
        Err(err) => Err(err),
    };
    match authorize_url {
        Ok(authorize_url) => (
            StatusCode::ACCEPTED,
            Json(json!({
                "ok": true,
                "status": "awaiting_browser",
                "authorize_url": authorize_url,
                "region": region,
            })),
        )
            .into_response(),
        Err(err) => {
            tracing::debug!("could not start the Meshy sign-in: {err}");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "oauth_start_failed",
                "could not start the Meshy sign-in",
            )
        }
    }
}

/// `POST /admin/api/cloud/auth/logout`
///
/// Clears stored local OAuth 2.1 credentials.
pub async fn handle_cloud_auth_logout(State(state): State<AdminState>) -> Response {
    state.account.cancel_link();
    let store = state.account.token_store();
    match store.clear().await {
        Ok(cleared) => Json(json!({
            "ok": true,
            "signed_in": false,
            "cleared": cleared,
        }))
        .into_response(),
        Err(err) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "logout_failed",
            format!("could not clear stored credentials: {err}"),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct LibraryQuery {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub page_size: Option<u32>,
    #[serde(default)]
    pub region: Option<String>,
    /// The `session` of `/auth/status` the page shows. When another account
    /// has signed in since, the answer is `409 account_changed`.
    #[serde(default)]
    pub session: Option<String>,
}

/// `GET /admin/api/cloud/library`
///
/// Lists the signed-in user's cloud tasks via Hosted MCP `list_tasks`.
pub async fn handle_cloud_library(
    State(state): State<AdminState>,
    Query(query): Query<LibraryQuery>,
) -> Response {
    if let Some(ref kind) = query.kind
        && !matches!(kind.as_str(), "models" | "images" | "")
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_kind",
            "kind must be 'models' or 'images'",
        );
    }
    let region_override = match query.region.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw) => match Region::from_str(raw) {
            Ok(r) => Some(r),
            Err(err) => {
                return error_response(StatusCode::BAD_REQUEST, "invalid_region", err.to_string());
            }
        },
        None => None,
    };

    let mcp = match build_mcp_client(&state, region_override, query.session) {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let page_size = query.page_size.map(|n| n.clamp(1, 50));
    match mcp
        .list_tasks(
            query.kind.as_deref(),
            query.filter.as_deref(),
            query.page,
            page_size,
        )
        .await
    {
        Ok(data) => Json(json!({
            "ok": true,
            "data": data,
        }))
        .into_response(),
        Err(err) => map_cloud_error(err, LibraryCall::List),
    }
}

#[derive(Debug, Deserialize)]
pub struct ResolveDownloadBody {
    pub task_id: String,
    #[serde(default = "default_glb")]
    pub format: String,
    pub dcc_type: String,
    #[serde(default)]
    pub region: Option<String>,
    /// As in [`LibraryQuery`]: the account whose list holds the model.
    #[serde(default)]
    pub session: Option<String>,
}

fn default_glb() -> String {
    "glb".to_string()
}

/// `POST /admin/api/cloud/library/resolve-download`
///
/// Calls Hosted MCP `download_model` and returns an allowlist-verified signed CDN URL
/// ready for `POST /admin/api/imports/import`.
pub async fn handle_cloud_resolve_download(
    State(state): State<AdminState>,
    Json(body): Json<ResolveDownloadBody>,
) -> Response {
    let task_id = body.task_id.trim();
    if task_id.is_empty() || !is_printable_text(task_id) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_task_id",
            "task_id is required and must be printable",
        );
    }
    let format = body.format.trim().to_ascii_lowercase();
    if !is_format(&format) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_format",
            "format must be a valid asset extension",
        );
    }
    let dcc_type = body.dcc_type.trim().to_ascii_lowercase();
    if !is_identifier(&dcc_type, MAX_IDENTIFIER_LEN) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_dcc_type",
            "dcc_type is required and must be a valid identifier",
        );
    }
    let region_override = match body.region.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw) => match Region::from_str(raw) {
            Ok(r) => Some(r),
            Err(err) => {
                return error_response(StatusCode::BAD_REQUEST, "invalid_region", err.to_string());
            }
        },
        None => None,
    };

    let mcp = match build_mcp_client(&state, region_override, body.session) {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let consumer = dcc_type_to_consumer(&dcc_type);
    match mcp
        .download_model(task_id, &format, Some(&consumer), Some(true))
        .await
    {
        Ok(downloaded) => match validate_meshy_cdn_url(&downloaded.url) {
            Ok(validated) => Json(json!({
                "ok": true,
                "url": validated.to_string(),
                "format": format,
                "task_id": task_id,
            }))
            .into_response(),
            Err(err) => {
                let err = match err {
                    // A link that is no link: refused all the same.
                    CloudError::InvalidUrl { reason, .. } => CloudError::DisallowedCdnUrl(reason),
                    other => other,
                };
                map_cloud_error(err, LibraryCall::Download)
            }
        },
        Err(err) => map_cloud_error(err, LibraryCall::Download),
    }
}

/// `GET /admin/api/pending-imports`. Each link names the job its current
/// attempt started (`job_id`), so a reloaded page follows that job.
pub async fn handle_pending_imports_list(State(state): State<AdminState>) -> Response {
    let imports = state.imports();
    let items: Vec<Value> = state
        .pending_imports
        .list_pending(imports)
        .into_iter()
        .map(|item| {
            let job_id = item
                .attempt_request_id
                .as_deref()
                .and_then(|request_id| imports.job_id_for_request(request_id));
            let mut listed = json!(item);
            if let Some(job_id) = job_id {
                listed["job_id"] = json!(job_id);
            }
            listed
        })
        .collect();
    Json(json!({
        "ok": true,
        "items": items,
    }))
    .into_response()
}

/// `POST /admin/api/pending-imports`
pub async fn handle_pending_imports_enqueue(
    State(state): State<AdminState>,
    Json(body): Json<EnqueuePendingImportBody>,
) -> Response {
    match state.pending_imports.enqueue(body, state.imports()) {
        Ok(item) => (
            StatusCode::CREATED,
            Json(json!({
                "ok": true,
                "item": item,
            })),
        )
            .into_response(),
        Err((code, message)) => error_response(StatusCode::BAD_REQUEST, &code, message),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ConfirmPendingImportBody {
    #[serde(default)]
    pub instance_id: Option<String>,
    #[serde(default)]
    pub conflict_policy: Option<String>,
    #[serde(default)]
    pub auto_launch_confirmed: Option<bool>,
    #[serde(default)]
    pub mark_confirmed: Option<bool>,
    /// Start a new import attempt: the link's last one ended without
    /// importing, or the user checked that it did not.
    #[serde(default)]
    pub new_attempt: Option<bool>,
}

/// `POST /admin/api/pending-imports/{id}/confirm`
///
/// Returns a ready-to-submit `/admin/api/imports/import` request for a
/// pending link import: its ticket, which the import redeems only now that
/// the user confirmed, and the request ID of the link's current attempt. The
/// first confirmation, and one asking for `new_attempt` once the current
/// attempt's import has ended, start an attempt with a new request ID, so
/// confirming after a refused import (another account, say) is a new import
/// rather than the earlier one. When the current attempt already started a
/// job, `job_id` names it: follow that job instead of submitting. Otherwise
/// the link is not dismissed until the page's submission has its job or was
/// refused, or for a few seconds when the page does not submit it.
pub async fn handle_pending_imports_confirm(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    body: Option<Json<ConfirmPendingImportBody>>,
) -> Response {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let Some(item) = state.pending_imports.get(&id, state.imports()) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "pending_import_not_found",
            "the pending import was not found or has expired",
        );
    };

    let conflict_policy = match body.conflict_policy {
        Some(policy) => {
            let norm = policy.trim().to_ascii_lowercase();
            if !ALLOWED_CONFLICT_POLICIES.contains(&norm.as_str()) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_conflict_policy",
                    format!(
                        "conflict_policy must be one of: {}",
                        ALLOWED_CONFLICT_POLICIES.join(", ")
                    ),
                );
            }
            norm
        }
        None => "ask".to_string(),
    };

    let instance_id = body
        .instance_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // A job this item's attempt already started answers a later confirmation
    // (a reloaded page), whose choices may no longer match that job's request.
    // The attempt's request ID is new, so no other import has used it.
    // Otherwise the page submits the import, and the link stays meanwhile.
    let ConfirmedAttempt { request_id, job_id } = match state.pending_imports.confirm_attempt(
        &id,
        body.new_attempt.unwrap_or(false),
        state.imports(),
    ) {
        Ok(attempt) => attempt,
        Err(ConfirmRefusal::NotFound) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "pending_import_not_found",
                format!("pending import '{id}' was not found or has expired"),
            );
        }
        Err(ConfirmRefusal::Expired) => {
            return error_response(
                StatusCode::GONE,
                "ticket_expired",
                "this link has expired; send the model from the Meshy website again",
            );
        }
    };

    if body.mark_confirmed.unwrap_or(false) {
        let _ =
            state
                .pending_imports
                .set_status(&id, PendingImportStatus::Confirmed, state.imports());
    }

    let mut import_request = serde_json::Map::new();
    import_request.insert("request_id".into(), json!(request_id));
    import_request.insert("dcc_type".into(), json!(item.dcc_type));
    // No format: Meshy picks it when the import redeems the ticket.
    import_request.insert("ticket".into(), json!(item.ticket));
    import_request.insert("conflict_policy".into(), json!(conflict_policy));
    if let Some(inst) = instance_id {
        import_request.insert("instance_id".into(), json!(inst));
    }
    if let Some(name) = item.name {
        import_request.insert("name".into(), json!(name));
    }
    if let Some(auto_launch) = body.auto_launch_confirmed {
        import_request.insert("auto_launch_confirmed".into(), json!(auto_launch));
    }

    let mut answer = json!({
        "ok": true,
        "id": item.id,
        "import_request": Value::Object(import_request),
    });
    if let Some(job_id) = job_id {
        answer["job_id"] = json!(job_id);
    }
    Json(answer).into_response()
}

/// `POST /admin/api/pending-imports/{id}/dismiss`. A link whose current
/// attempt's import has not ended stays (`409 import_running`), so no page
/// hides an import that can still reach the scene: the page follows that
/// import and cancels it there, or decides (or cancels) a job that waits for
/// a decision. That includes an import a confirmation handed to a page that
/// has not submitted it yet, or whose submission the gateway is still
/// admitting. Dismissing never cancels an import.
pub async fn handle_pending_imports_dismiss(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Response {
    match state.pending_imports.dismiss(&id, state.imports()) {
        Ok(item) => Json(json!({
            "ok": true,
            "item": item,
        }))
        .into_response(),
        Err(DismissRefusal::ImportUnsettled) => error_response(
            StatusCode::CONFLICT,
            "import_running",
            "the link's import is starting or has not ended; cancel the import instead",
        ),
        Err(DismissRefusal::NotFound) => error_response(
            StatusCode::NOT_FOUND,
            "pending_import_not_found",
            format!("pending import '{id}' was not found"),
        ),
    }
}
