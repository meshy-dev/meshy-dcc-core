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
//! - Re-validates every `meshy-dcc://import` URL and Hosted MCP `download_model` URL
//!   against `meshy_dcc_cloud::validate_meshy_cdn_url`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use meshy_dcc_cloud::import_params::{
    ALLOWED_CONFLICT_POLICIES, MAX_IDENTIFIER_LEN, is_format, is_identifier, is_printable_text,
    is_safe_name,
};
use meshy_dcc_cloud::{
    AuthManager, CloudError, CloudProfile, HostedMcpClient, Region, TokenStore,
    dcc_type_to_consumer, validate_meshy_cdn_url,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::gateway::admin::state::AdminState;
use crate::gateway::origin_guard::is_loopback_authority;

/// Maximum number of pending `meshy-dcc://import` items retained in memory.
const MAX_PENDING_IMPORTS: usize = 32;

/// Expiration window for unconfirmed pending imports (15 minutes).
const PENDING_IMPORT_TTL_SECS: u64 = 15 * 60;

/// Maximum time to wait for the loopback OAuth callback server to bind and emit its authorize URL.
const LOGIN_START_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Route layer: a browser may call this only from the gateway's own pages.
///
/// Other pages on this computer (a dev server on `localhost:3000`, say) pass
/// the gateway-wide origin guard, but must not read the user's account status
/// or Meshy library, get download links, start a sign-in, sign the user out,
/// or list, queue, confirm or dismiss imports. The allowlist environment
/// variables of the origin guard do not apply here.
pub async fn own_page_only(req: Request<Body>, next: Next) -> Response {
    if !from_own_page(req.headers()) {
        return error_response(
            StatusCode::FORBIDDEN,
            "origin_not_allowed",
            "only the Meshy DCC window of this gateway can make this request",
        );
    }
    next.run(req).await
}

/// Whether a request comes from a page this gateway served, or from a program
/// that is not a browser (no `Origin` and no `Sec-Fetch-Site`).
pub(crate) fn from_own_page(headers: &HeaderMap) -> bool {
    let origins: Vec<_> = headers.get_all(header::ORIGIN).iter().collect();
    let fetch_site = headers
        .get("sec-fetch-site")
        .map(|value| value.to_str().unwrap_or_default());
    if origins.is_empty() && fetch_site.is_none() {
        return true;
    }
    // A loopback address the browser cannot have reached by DNS rebinding.
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|host| is_loopback_authority(host))
    else {
        return false;
    };
    match origins.as_slice() {
        // Same-origin GET requests carry no `Origin`.
        [] => fetch_site == Some("same-origin"),
        [origin] => origin
            .to_str()
            .ok()
            .and_then(|origin| origin.strip_prefix("http://"))
            .is_some_and(|authority| authority.eq_ignore_ascii_case(host)),
        _ => false,
    }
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingImportItem {
    pub id: String,
    /// The link's own request ID: reopening the link finds this item by it.
    pub request_id: String,
    /// Request ID of the current import attempt, once a retry started one.
    #[serde(skip)]
    pub attempt_request_id: Option<String>,
    /// Whether a job under the current attempt's request ID is this item's:
    /// no job had that ID when the item first handed it out. An earlier card
    /// of the same link may own the job of the link's own request ID.
    #[serde(skip)]
    pub owns_attempt_job: Option<bool>,
    pub dcc_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub animation: Option<bool>,
    pub created_at_unix: u64,
    pub expires_at_unix: u64,
    pub status: PendingImportStatus,
}

/// Request payload for `POST /admin/api/pending-imports`.
#[derive(Debug, Clone, Deserialize)]
pub struct EnqueuePendingImportBody {
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(alias = "dcc")]
    pub dcc_type: String,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub instance_id: Option<String>,
    #[serde(default)]
    pub conflict_policy: Option<String>,
    #[serde(default)]
    pub animation: Option<bool>,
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

    /// Validate and enqueue a `meshy-dcc://import` payload.
    pub fn enqueue(
        &self,
        body: EnqueuePendingImportBody,
    ) -> Result<PendingImportItem, (String, String)> {
        let dcc_type = body.dcc_type.trim().to_ascii_lowercase();
        if !is_identifier(&dcc_type, MAX_IDENTIFIER_LEN) {
            return Err((
                "invalid_dcc_type".to_string(),
                "dcc_type is required and must be a valid identifier".to_string(),
            ));
        }

        let (url, source_host) = match body.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            Some(raw) => {
                let parsed = validate_meshy_cdn_url(raw).map_err(|err| {
                    (
                        "disallowed_url".to_string(),
                        format!("rejected import URL: {err}"),
                    )
                })?;
                let host = parsed.host_str().map(str::to_string);
                (Some(parsed.to_string()), host)
            }
            None => (None, None),
        };

        let task_id = body
            .task_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(ref tid) = task_id
            && !is_printable_text(tid)
        {
            return Err((
                "invalid_task_id".to_string(),
                "task_id must be 1..=128 printable characters".to_string(),
            ));
        }

        if url.is_none() && task_id.is_none() {
            return Err((
                "missing_source".to_string(),
                "pending import requires either 'url' or 'task_id'".to_string(),
            ));
        }

        let format = match body
            .format
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            Some(fmt) => {
                if !is_format(&fmt) {
                    return Err((
                        "invalid_format".to_string(),
                        "format must be an alphanumeric extension".to_string(),
                    ));
                }
                Some(fmt)
            }
            None => None,
        };

        let conflict_policy = match body
            .conflict_policy
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            Some(policy) => {
                if !ALLOWED_CONFLICT_POLICIES.contains(&policy.as_str()) {
                    return Err((
                        "invalid_conflict_policy".to_string(),
                        format!(
                            "conflict_policy must be one of: {}",
                            ALLOWED_CONFLICT_POLICIES.join(", ")
                        ),
                    ));
                }
                Some(policy)
            }
            None => None,
        };

        let name =
            validate_optional_name(body.name).map_err(|msg| ("invalid_name".to_string(), msg))?;

        let instance_id = body
            .instance_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let request_id = body
            .request_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && is_printable_text(s))
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        let now = now_unix_secs();
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now);

        // Deduplicate active pending requests with the same request_id.
        if let Some(existing) = guard.iter().find(|item| {
            item.request_id == request_id && item.status == PendingImportStatus::Pending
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
            owns_attempt_job: None,
            dcc_type,
            format,
            url,
            source_host,
            task_id,
            name,
            instance_id,
            conflict_policy,
            animation: body.animation,
            created_at_unix: now,
            expires_at_unix: now.saturating_add(PENDING_IMPORT_TTL_SECS),
            status: PendingImportStatus::Pending,
        };
        guard.push_back(item.clone());
        Ok(item)
    }

    /// Return all active unconfirmed items (newest first).
    #[must_use]
    pub fn list_pending(&self) -> Vec<PendingImportItem> {
        let now = now_unix_secs();
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now);
        guard
            .iter()
            .rev()
            .filter(|item| item.status == PendingImportStatus::Pending)
            .cloned()
            .collect()
    }

    /// Look up one active item by ID.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<PendingImportItem> {
        let now = now_unix_secs();
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now);
        guard.iter().find(|item| item.id == id).cloned()
    }

    /// Mark an item confirmed or dismissed.
    pub fn set_status(&self, id: &str, status: PendingImportStatus) -> Option<PendingImportItem> {
        let now = now_unix_secs();
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now);
        let item = guard.iter_mut().find(|item| item.id == id)?;
        item.status = status;
        Some(item.clone())
    }

    /// Give `id` a new request ID for a new import attempt. Later
    /// confirmations return it, so a reloaded page finds that attempt's job.
    /// The link keeps its own request ID, so reopening it finds this item.
    pub(crate) fn start_new_attempt(&self, id: &str) -> Option<String> {
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now_unix_secs());
        let item = guard.iter_mut().find(|item| item.id == id)?;
        let request_id = Uuid::new_v4().to_string();
        item.attempt_request_id = Some(request_id.clone());
        item.owns_attempt_job = Some(true);
        Some(request_id)
    }

    /// Whether a job under `id`'s current attempt request ID is that item's.
    /// The first call decides: the item owns the job only when `unused` (no
    /// job had the ID when the item first handed it out).
    pub(crate) fn owns_attempt_job(&self, id: &str, unused: bool) -> bool {
        let mut guard = self.items.lock();
        prune_expired(&mut guard, now_unix_secs());
        guard
            .iter_mut()
            .find(|item| item.id == id)
            .is_some_and(|item| *item.owns_attempt_job.get_or_insert(unused))
    }
}

fn prune_expired(items: &mut VecDeque<PendingImportItem>, now: u64) {
    items.retain(|item| item.expires_at_unix > now && item.status == PendingImportStatus::Pending);
}

#[derive(Debug, Clone)]
struct ActiveLoginSession {
    authorize_url: String,
    region: Region,
    expires_at_unix: u64,
}

/// Tracks an in-flight OAuth 2.1 browser authorization flow initiated by `meshy-dcc ui`.
#[derive(Debug, Default)]
pub struct CloudLoginTracker {
    active: Mutex<Option<ActiveLoginSession>>,
}

impl CloudLoginTracker {
    fn get_active(&self, region: Region) -> Option<ActiveLoginSession> {
        let now = now_unix_secs();
        let mut guard = self.active.lock();
        if let Some(ref session) = *guard {
            if session.expires_at_unix > now && session.region == region {
                return Some(session.clone());
            }
            if session.expires_at_unix <= now {
                *guard = None;
            }
        }
        None
    }

    fn set_active(&self, authorize_url: String, region: Region) {
        let now = now_unix_secs();
        *self.active.lock() = Some(ActiveLoginSession {
            authorize_url,
            region,
            expires_at_unix: now.saturating_add(300),
        });
    }

    fn clear(&self) {
        *self.active.lock() = None;
    }
}

/// Optional overrides for hermetic tests (never set in production runtime).
#[derive(Debug, Clone, Default)]
pub struct CloudAdminOverrides {
    pub token_store_dir: Option<PathBuf>,
    pub mcp_url_override: Option<String>,
    pub oauth_issuer_override: Option<String>,
    pub disable_env_api_key: bool,
}

fn token_store_for(state: &AdminState) -> TokenStore {
    match &state.cloud_overrides.token_store_dir {
        Some(dir) => TokenStore::new(dir),
        None => TokenStore::default_store(),
    }
}

fn cloud_profile_for(state: &AdminState, region: Region) -> CloudProfile {
    let mut profile = CloudProfile::from_env(region);
    if let Some(ref mcp) = state.cloud_overrides.mcp_url_override {
        profile.mcp_resource = mcp.clone();
    }
    if let Some(ref issuer) = state.cloud_overrides.oauth_issuer_override {
        profile.oauth_issuer = issuer.clone();
    }
    profile
}

// The error is the response the handler returns at once.
#[allow(clippy::result_large_err)]
fn build_mcp_client(
    state: &AdminState,
    region_override: Option<Region>,
) -> Result<HostedMcpClient, Response> {
    let store = token_store_for(state);
    let region = region_override
        .or_else(|| store.load().ok().flatten().map(|c| c.region))
        .unwrap_or(Region::Global);
    let profile = cloud_profile_for(state, region);
    let mut auth = AuthManager::new(store, profile).map_err(|err| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "cloud_init_failed",
            format!("failed to initialize Meshy cloud client: {err}"),
        )
    })?;
    if state.cloud_overrides.disable_env_api_key {
        auth = auth.without_env_api_key();
    }
    Ok(HostedMcpClient::new(Arc::new(auth)))
}

fn map_cloud_error(err: CloudError) -> Response {
    match err {
        CloudError::NotSignedIn | CloudError::MissingRefreshToken => {
            error_response(StatusCode::UNAUTHORIZED, "not_signed_in", err.to_string())
        }
        // The token endpoint refused the refresh token (expired or revoked):
        // the session cannot be renewed, so the user has to sign in again.
        CloudError::OAuthProtocol { ref error, .. } if error == "invalid_grant" => {
            error_response(StatusCode::UNAUTHORIZED, "not_signed_in", err.to_string())
        }
        CloudError::InvalidRegion(_) | CloudError::InvalidUrl { .. } => {
            error_response(StatusCode::BAD_REQUEST, "invalid_request", err.to_string())
        }
        CloudError::DisallowedCdnUrl(_) => {
            error_response(StatusCode::BAD_GATEWAY, "disallowed_url", err.to_string())
        }
        other => error_response(
            StatusCode::BAD_GATEWAY,
            "cloud_mcp_error",
            other.to_string(),
        ),
    }
}

/// `GET /admin/api/cloud/auth/status`
///
/// Returns public-safe sign-in metadata (never exposes tokens or local secret paths).
pub async fn handle_cloud_auth_status(State(state): State<AdminState>) -> Response {
    let store = token_store_for(&state);
    let check_env = !state.cloud_overrides.disable_env_api_key;
    match store.status(check_env) {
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
/// Starts a loopback OAuth 2.1 Authorization Code + PKCE flow in the background
/// and returns the browser authorization URL immediately so the UI can open it
/// and poll `/admin/api/cloud/auth/status`.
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

    if let Some(existing) = state.cloud_login.get_active(region) {
        return (
            StatusCode::ACCEPTED,
            Json(json!({
                "ok": true,
                "status": "awaiting_browser",
                "authorize_url": existing.authorize_url,
                "region": existing.region,
            })),
        )
            .into_response();
    }

    let store = token_store_for(&state);
    let profile = cloud_profile_for(&state, region);
    let auth = match AuthManager::new(store, profile) {
        Ok(a) => a,
        Err(err) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "oauth_init_failed",
                format!("could not initialize OAuth client: {err}"),
            );
        }
    };

    let (tx, rx) = oneshot::channel::<String>();
    let tx_cell = Arc::new(Mutex::new(Some(tx)));
    let tracker = state.cloud_login.clone();

    tokio::spawn(async move {
        let tx_inner = tx_cell.clone();
        let result = auth
            .login_authorization_code(move |authorize_url| {
                if let Some(sender) = tx_inner.lock().take() {
                    let _ = sender.send(authorize_url.to_string());
                }
            })
            .await;
        tracker.clear();
        if let Err(err) = result {
            tracing::debug!("UI OAuth login flow did not complete: {err}");
        }
    });

    match tokio::time::timeout(LOGIN_START_TIMEOUT, rx).await {
        Ok(Ok(authorize_url)) => {
            state.cloud_login.set_active(authorize_url.clone(), region);
            (
                StatusCode::ACCEPTED,
                Json(json!({
                    "ok": true,
                    "status": "awaiting_browser",
                    "authorize_url": authorize_url,
                    "region": region,
                })),
            )
                .into_response()
        }
        Ok(Err(_)) => error_response(
            StatusCode::BAD_GATEWAY,
            "oauth_start_failed",
            "OAuth authorization listener closed before emitting an authorization URL",
        ),
        Err(_) => error_response(
            StatusCode::GATEWAY_TIMEOUT,
            "oauth_start_timeout",
            "timed out preparing Meshy OAuth authorization URL",
        ),
    }
}

/// `POST /admin/api/cloud/auth/logout`
///
/// Clears stored local OAuth 2.1 credentials.
pub async fn handle_cloud_auth_logout(State(state): State<AdminState>) -> Response {
    state.cloud_login.clear();
    let store = token_store_for(&state);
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

    let mcp = match build_mcp_client(&state, region_override) {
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
        Err(err) => map_cloud_error(err),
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

    let mcp = match build_mcp_client(&state, region_override) {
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
            Err(err) => error_response(
                StatusCode::BAD_GATEWAY,
                "disallowed_download_url",
                format!("Hosted MCP returned a non-allowlisted download URL: {err}"),
            ),
        },
        Err(err) => map_cloud_error(err),
    }
}

/// `GET /admin/api/pending-imports`
pub async fn handle_pending_imports_list(State(state): State<AdminState>) -> Response {
    let items = state.pending_imports.list_pending();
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
    match state.pending_imports.enqueue(body) {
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
    /// Model format the user chose for a link that does not name one.
    #[serde(default)]
    pub format: Option<String>,
    /// Start a new import attempt: the link's last one ended without
    /// importing, or the user checked that it did not.
    #[serde(default)]
    pub new_attempt: Option<bool>,
}

/// `POST /admin/api/pending-imports/{id}/confirm`
///
/// Resolves a pending import's download URL (calling Hosted MCP `download_model`
/// if only `task_id` was provided) and returns a ready-to-submit
/// `/admin/api/imports/import` request body. When the link's current attempt
/// already started a job, `job_id` names it: follow that job instead of
/// submitting.
pub async fn handle_pending_imports_confirm(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    body: Option<Json<ConfirmPendingImportBody>>,
) -> Response {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let Some(item) = state.pending_imports.get(&id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "pending_import_not_found",
            format!("pending import '{id}' was not found or has expired"),
        );
    };

    let conflict_policy = match body
        .conflict_policy
        .or_else(|| item.conflict_policy.clone())
    {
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

    let resolved_url = if let Some(ref url) = item.url {
        match validate_meshy_cdn_url(url) {
            Ok(valid) => valid.to_string(),
            Err(err) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "disallowed_url",
                    format!("pending import URL rejected: {err}"),
                );
            }
        }
    } else if let Some(ref task_id) = item.task_id {
        let mcp = match build_mcp_client(&state, None) {
            Ok(c) => c,
            Err(resp) => return resp,
        };
        let fmt = item.format.as_deref().unwrap_or("glb");
        let consumer = dcc_type_to_consumer(&item.dcc_type);
        match mcp
            .download_model(task_id, fmt, Some(&consumer), Some(true))
            .await
        {
            Ok(downloaded) => match validate_meshy_cdn_url(&downloaded.url) {
                Ok(valid) => valid.to_string(),
                Err(err) => {
                    return error_response(
                        StatusCode::BAD_GATEWAY,
                        "disallowed_download_url",
                        format!("Hosted MCP returned a non-allowlisted download URL: {err}"),
                    );
                }
            },
            Err(err) => return map_cloud_error(err),
        }
    } else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "missing_source",
            "pending import has neither url nor task_id",
        );
    };

    // The format names the model; a `.zip` holds one and does not say which.
    let chosen = body.format.map(|f| f.trim().to_ascii_lowercase());
    if let Some(ref f) = chosen
        && (!is_format(f) || f == "zip")
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_format",
            "format must name the model format (glb, fbx, obj, ...), not zip",
        );
    }
    let named = chosen.or_else(|| item.format.clone().filter(|f| f != "zip"));
    let from_url = url::Url::parse(&resolved_url).ok().and_then(|u| {
        std::path::Path::new(u.path())
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| is_format(s))
    });
    let format = match (named, from_url) {
        (Some(format), _) => format,
        (None, Some(ext)) if ext == "zip" => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "missing_format",
                "this link points to a .zip without naming the model format in it; choose the format",
            );
        }
        (None, Some(ext)) => ext,
        (None, None) => "glb".to_string(),
    };

    let instance_id = body
        .instance_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or(item.instance_id.clone());

    let request_id = if body.new_attempt.unwrap_or(false) {
        let Some(request_id) = state.pending_imports.start_new_attempt(&id) else {
            return error_response(
                StatusCode::NOT_FOUND,
                "pending_import_not_found",
                format!("pending import '{id}' was not found or has expired"),
            );
        };
        request_id
    } else {
        item.attempt_request_id
            .clone()
            .unwrap_or_else(|| item.request_id.clone())
    };
    // A job this item's attempt already started answers a later confirmation
    // (a reloaded page), whose choices may no longer match that job's request.
    // Another card's job goes through submission and its request ID check.
    let job_id = state.imports().job_id_for_request(&request_id);
    let owned = state
        .pending_imports
        .owns_attempt_job(&id, job_id.is_none());
    let job_id = job_id.filter(|_| owned);

    if body.mark_confirmed.unwrap_or(false) {
        let _ = state
            .pending_imports
            .set_status(&id, PendingImportStatus::Confirmed);
    }

    let mut import_request = serde_json::Map::new();
    import_request.insert("request_id".into(), json!(request_id));
    import_request.insert("dcc_type".into(), json!(item.dcc_type));
    import_request.insert("url".into(), json!(resolved_url));
    import_request.insert("format".into(), json!(format));
    import_request.insert("conflict_policy".into(), json!(conflict_policy));
    if let Some(inst) = instance_id {
        import_request.insert("instance_id".into(), json!(inst));
    }
    if let Some(name) = item.name {
        import_request.insert("name".into(), json!(name));
    }
    if let Some(animation) = item.animation {
        import_request.insert("animation".into(), json!(animation));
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

/// `POST /admin/api/pending-imports/{id}/dismiss`
pub async fn handle_pending_imports_dismiss(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Response {
    match state
        .pending_imports
        .set_status(&id, PendingImportStatus::Dismissed)
    {
        Some(item) => Json(json!({
            "ok": true,
            "item": item,
        }))
        .into_response(),
        None => error_response(
            StatusCode::NOT_FOUND,
            "pending_import_not_found",
            format!("pending import '{id}' was not found"),
        ),
    }
}
