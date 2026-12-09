//! The Meshy website's Send To entry point: `/webapp/v1/*` on the gateway's
//! loopback listener.
//!
//! The website asks the local gateway for import targets and sends it an
//! import ticket to import into one exact DCC instance; the gateway redeems
//! the ticket with its own Meshy account. This crate owns only what is
//! specific to that browser entry point:
//!
//! - the routes under `/webapp/v1`, `GET /webapp/v1/status` (the version,
//!   whether a Meshy account is connected, and what to do for each DCC; see
//!   [`StatusResponse`]) and `POST /webapp/v1/account/link` (connect one);
//! - the website Origin, CORS and Private Network Access rules (`cors`);
//! - the switch that turns website imports on (`MESHY_DCC_WEBAPP_IMPORT`),
//!   and the development exception that lets the website send a download URL
//!   instead of a ticket (`MESHY_DCC_WEBAPP_ALLOW_URL`).
//!
//! The import itself (targets, validation, redeem, download, the texture
//! channels of Meshy asset packages, jobs, conflict resolution) is the
//! gateway's import service, shared with the local entry points and reached
//! through [`ExtensionContext::import_service`]. The account is the gateway's
//! ([`ExtensionContext::account`]), shared with the management page. The
//! import routes are served with the same request and response shapes as the
//! management page's `/admin/api/imports`.
//!
//! A binary that wants the entry point calls [`register`] once at startup,
//! before it starts a gateway.

mod cors;
mod status;

#[cfg(test)]
mod status_tests;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, middleware, routing};
use serde::Serialize;
use tower_http::limit::RequestBodyLimitLayer;

use meshy_dcc_gateway::account::{AccountState, GatewayAccount, Region};
use meshy_dcc_gateway::import::{
    ImportErrorResponse, ImportGate, ImportService, InstallCommand, import_body_limit,
    import_routes, json_object,
};
use meshy_dcc_gateway::{ExtensionContext, LoopbackExtension, register_loopback_extension};

pub use cors::{BUILTIN_WEBAPP_ORIGINS, WEBAPP_ALLOWED_ORIGINS_ENV, webapp_origin_allowed};
pub use status::{
    DccAction, DccInstance, DccStatus, StatusResponse, WEBAPP_PROTOCOL_VERSION, dcc_statuses,
};

/// Where the routes are nested on the gateway.
pub const WEBAPP_MOUNT_PREFIX: &str = "/webapp/v1";

/// Turns on imports started from the Meshy website (`/webapp/v1/import`).
/// Off unless set to `1`, `true`, `yes` or `on`.
pub const WEBAPP_IMPORT_ENV: &str = "MESHY_DCC_WEBAPP_IMPORT";

/// Lets `/webapp/v1/import` take a download `url` instead of a `ticket`, for
/// development against a Meshy service that issues no tickets yet. Off unless
/// set to `1`. Such imports need no Meshy account.
pub const WEBAPP_ALLOW_URL_ENV: &str = "MESHY_DCC_WEBAPP_ALLOW_URL";

/// Error code returned while website imports are off, and the `/status`
/// `reason` of every DCC then.
pub const IMPORT_NOT_ENABLED: &str = "import_not_enabled";

/// Message returned while website imports are off.
pub const IMPORT_NOT_ENABLED_MESSAGE: &str = "Importing from the Meshy website is turned off in this version of Meshy DCC. To turn it on, start the gateway with MESHY_DCC_WEBAPP_IMPORT=1.";

/// Whether [`WEBAPP_IMPORT_ENV`] turns website imports on.
#[must_use]
pub fn webapp_import_enabled_from_env() -> bool {
    import_enabled_from(std::env::var(WEBAPP_IMPORT_ENV).ok().as_deref())
}

/// Whether [`WEBAPP_ALLOW_URL_ENV`] is `1`.
#[must_use]
pub fn webapp_allow_url_from_env() -> bool {
    std::env::var(WEBAPP_ALLOW_URL_ENV).is_ok_and(|value| value.trim() == "1")
}

fn import_enabled_from(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Serve `/webapp/v1/*` on every gateway this process starts from now on,
/// with website imports on or off as [`WEBAPP_IMPORT_ENV`] says.
pub fn register() {
    register_loopback_extension(Arc::new(WebappBridge::from_env()));
}

/// The `/webapp/v1` routes as a gateway loopback extension.
#[derive(Clone)]
pub struct WebappBridge {
    import_enabled: bool,
    allow_url: bool,
    import_service: Option<ImportService>,
    account: Option<GatewayAccount>,
    installable: Option<Vec<InstallCommand>>,
}

impl WebappBridge {
    /// Website imports on or off as [`WEBAPP_IMPORT_ENV`] says, and download
    /// URLs accepted as [`WEBAPP_ALLOW_URL_ENV`] says.
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(webapp_import_enabled_from_env()).allowing_urls(webapp_allow_url_from_env())
    }

    /// Website imports on (`true`) or off; tickets only.
    #[must_use]
    pub fn new(import_enabled: bool) -> Self {
        Self {
            import_enabled,
            allow_url: false,
            import_service: None,
            account: None,
            installable: None,
        }
    }

    /// Also accept a download `url` in place of a `ticket` (development).
    #[must_use]
    pub fn allowing_urls(mut self, allow_url: bool) -> Self {
        self.allow_url = allow_url;
        self
    }

    /// Import through `service` instead of a new import service of the
    /// gateway that mounts the routes.
    #[must_use]
    pub fn with_import_service(mut self, service: ImportService) -> Self {
        self.import_service = Some(service);
        self
    }

    /// Report and connect `account` instead of the gateway's own, and
    /// redeem tickets with it unless [`Self::with_import_service`] gives the
    /// import service.
    #[must_use]
    pub fn with_account(mut self, account: GatewayAccount) -> Self {
        self.account = Some(account);
        self
    }

    /// Report `connectors` as the connectors this system can install,
    /// instead of the bundled catalog's for this system.
    #[must_use]
    pub fn with_installable_connectors(mut self, connectors: Vec<InstallCommand>) -> Self {
        self.installable = Some(connectors);
        self
    }
}

impl LoopbackExtension for WebappBridge {
    fn mount_prefix(&self) -> &str {
        WEBAPP_MOUNT_PREFIX
    }

    fn router(&self, context: &ExtensionContext) -> Router {
        let service = match (&self.import_service, &self.account) {
            (Some(service), _) => service.clone(),
            (None, Some(account)) => context
                .import_service()
                .with_ticket_redeemer(Arc::new(account.clone())),
            (None, None) => context.import_service(),
        }
        .accepting_urls(self.allow_url)
        .expecting_tickets();
        let account = self.account.clone().unwrap_or_else(|| context.account());
        let gate: Option<ImportGate> = if self.import_enabled {
            context.register_activity_probe(service.activity_probe());
            context.register_activity_probe(account.activity_probe());
            None
        } else {
            Some(Arc::new(|| Some(import_not_enabled())))
        };
        let status = StatusState {
            core_version: context.gateway_info().version,
            import_enabled: self.import_enabled,
            service: service.clone(),
            account,
            installable: self.installable.clone(),
        };
        Router::new()
            .route("/status", routing::get(handle_status))
            .route("/account/link", routing::post(handle_account_link))
            .with_state(status)
            .merge(import_routes(service, WEBAPP_MOUNT_PREFIX, gate))
            .layer(RequestBodyLimitLayer::new(import_body_limit(
                context.body_max_bytes(),
            )))
            .layer(middleware::from_fn_with_state(
                context.clone(),
                cors::webapp_origin_cors_middleware,
            ))
    }
}

#[derive(Clone)]
struct StatusState {
    core_version: String,
    import_enabled: bool,
    service: ImportService,
    account: GatewayAccount,
    /// Replaces the bundled catalog's connectors for this system.
    installable: Option<Vec<InstallCommand>>,
}

/// `GET /webapp/v1/status`: always `200`, whether website imports are on or
/// off. Reads only memory and local files (the instance registry, install
/// receipts, the bundled catalog, the credential file): no network, no token
/// refresh, no credential lock. The only wait is the gateway's loopback
/// readiness probe of instances that are starting, 2 seconds at most in all.
async fn handle_status(State(state): State<StatusState>) -> Response {
    let mut targets = state.service.targets().await;
    if let Some(installable) = &state.installable {
        targets.install_commands.clone_from(installable);
    }
    let payload = StatusResponse {
        protocol_version: WEBAPP_PROTOCOL_VERSION,
        core_version: state.core_version.clone(),
        account_connected: state.account.view().state == AccountState::SignedIn,
        dccs: dcc_statuses(state.import_enabled, &targets),
    };
    (StatusCode::OK, Json(payload)).into_response()
}

/// Response for `POST /webapp/v1/account/link`: what the website needs to
/// send the user to its own sign-in page, which returns to the gateway.
///
/// The custom [`std::fmt::Debug`] implementation redacts `state`.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct AccountLinkResponse {
    pub state: String,
    pub code_challenge: String,
    pub redirect_uri: String,
    pub expires_in: u64,
}

impl std::fmt::Debug for AccountLinkResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountLinkResponse")
            .field("state", &"[REDACTED]")
            .field("code_challenge", &self.code_challenge)
            .field("redirect_uri", &self.redirect_uri)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// `POST /webapp/v1/account/link` with `{"region": "global" | "cn"}`: start
/// (or hand out the waiting) sign-in that connects this gateway to the
/// user's Meshy account. Answers without the network.
async fn handle_account_link(
    State(state): State<StatusState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.import_enabled {
        return import_not_enabled();
    }
    let object = match json_object(&headers, &body) {
        Ok(object) => object,
        Err(response) => return response,
    };
    if object.keys().any(|key| key != "region") {
        return error(
            StatusCode::BAD_REQUEST,
            "unknown_field",
            "the only field is 'region'",
        );
    }
    let Some(region) = object
        .get("region")
        .and_then(serde_json::Value::as_str)
        .and_then(Region::parse_exact)
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_region",
            "region must be 'global' or 'cn'",
        );
    };
    match state.account.start_link(region).await {
        Ok(start) => (
            StatusCode::OK,
            Json(AccountLinkResponse {
                state: start.params.state,
                code_challenge: start.params.code_challenge,
                redirect_uri: start.params.redirect_uri,
                expires_in: start.expires_in,
            }),
        )
            .into_response(),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Meshy DCC could not start connecting the account",
        ),
    }
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(ImportErrorResponse::new(code, message))).into_response()
}

/// The response while website imports are off ([`WEBAPP_IMPORT_ENV`]).
fn import_not_enabled() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(ImportErrorResponse::new(
            IMPORT_NOT_ENABLED,
            IMPORT_NOT_ENABLED_MESSAGE,
        )),
    )
        .into_response()
}
