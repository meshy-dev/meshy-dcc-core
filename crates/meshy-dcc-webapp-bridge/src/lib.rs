//! The Meshy website's Send To entry point: `/webapp/v1/*` on the gateway's
//! loopback listener.
//!
//! The website asks the local gateway what to do for each DCC and sends it an
//! import ticket to import into one exact DCC instance; the gateway redeems
//! the ticket with its own Meshy account. This crate owns only what is
//! specific to that browser entry point:
//!
//! - its four routes, with the website's own request and response shapes:
//!   `GET /webapp/v1/status` (the version, the management page, whether a
//!   Meshy account is connected and can import, and what to do for each
//!   DCC; see [`StatusResponse`]),
//!   `POST /webapp/v1/import`, `GET /webapp/v1/jobs/{job_id}` and
//!   `POST /webapp/v1/jobs/{job_id}/cancel` (see [`api`]);
//! - when the website falls back to its older Send To plugins
//!   (`legacy_fallback`, `action: legacy`);
//! - the website Origin, CORS and Private Network Access rules (`cors`);
//! - the switch that turns website imports on (`MESHY_DCC_WEBAPP_IMPORT`).
//!
//! The import itself (targets, validation, redeem, download, the texture
//! channels of Meshy asset packages, jobs, cancelling) is the gateway's import
//! service, shared with the local entry points and reached through
//! [`ExtensionContext::import_service`]. The website's imports are
//! non-interactive and take only tickets. The account is the gateway's
//! ([`ExtensionContext::account`]), shared with the management page; the
//! website connects it through the gateway's own connect page.
//!
//! A binary that wants the entry point calls [`register`] once at startup,
//! before it starts a gateway.

pub mod api;
mod cors;
pub mod diagnostics;
mod status;
mod usage;

#[cfg(test)]
mod api_tests;
#[cfg(test)]
mod diagnostics_tests;
#[cfg(test)]
mod running_host_tests;
#[cfg(test)]
mod status_tests;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, middleware, routing};
use tower_http::limit::RequestBodyLimitLayer;

use meshy_dcc_gateway::account::{AccountState, GatewayAccount};
use meshy_dcc_gateway::import::{ImportService, InstallCommand, import_body_limit};
use meshy_dcc_gateway::{ExtensionContext, LoopbackExtension, register_loopback_extension};

pub use cors::{
    BUILTIN_WEBAPP_ORIGINS, WEBAPP_ALLOWED_ORIGINS_ENV, webapp_origin_allowed,
    webapp_origin_allowed_for_host,
};
pub use status::{
    DccAction, DccInstance, DccStatus, StatusResponse, WEBAPP_PROTOCOL_VERSION, dcc_statuses,
};

/// Where the routes are nested on the gateway.
pub const WEBAPP_MOUNT_PREFIX: &str = "/webapp/v1";

/// Controls imports started from the Meshy website (`/webapp/v1/import`).
/// On by default; set to `0`, `false`, `no` or `off` to disable.
pub const WEBAPP_IMPORT_ENV: &str = "MESHY_DCC_WEBAPP_IMPORT";

/// Error code returned while website imports are off, and the `/status`
/// `reason` of every DCC then.
pub const IMPORT_NOT_ENABLED: &str = "import_not_enabled";

/// Message returned while website imports are off.
pub const IMPORT_NOT_ENABLED_MESSAGE: &str = "Importing from the Meshy website is disabled (MESHY_DCC_WEBAPP_IMPORT=0). Unset MESHY_DCC_WEBAPP_IMPORT or set MESHY_DCC_WEBAPP_IMPORT=1 and restart the gateway to turn it back on.";

/// Whether [`WEBAPP_IMPORT_ENV`] leaves website imports enabled (on by default).
#[must_use]
pub fn webapp_import_enabled_from_env() -> bool {
    import_enabled_from(std::env::var(WEBAPP_IMPORT_ENV).ok().as_deref())
}

fn import_enabled_from(value: Option<&str>) -> bool {
    !value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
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
    import_service: Option<ImportService>,
    account: Option<GatewayAccount>,
    installable: Option<Vec<InstallCommand>>,
}

impl WebappBridge {
    /// Website imports on or off as [`WEBAPP_IMPORT_ENV`] says.
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(webapp_import_enabled_from_env())
    }

    /// Website imports on (`true`) or off. They take import tickets only, in
    /// every environment.
    #[must_use]
    pub fn new(import_enabled: bool) -> Self {
        Self {
            import_enabled,
            import_service: None,
            account: None,
            installable: None,
        }
    }

    /// Import through `service` (as a non-interactive, ticket-only service)
    /// instead of a new import service of the
    /// gateway that mounts the routes.
    #[must_use]
    pub fn with_import_service(mut self, service: ImportService) -> Self {
        self.import_service = Some(service);
        self
    }

    /// Report `account` instead of the gateway's own, and redeem tickets
    /// with it unless [`Self::with_import_service`] gives the
    /// import service.
    #[must_use]
    pub fn with_account(mut self, account: GatewayAccount) -> Self {
        self.account = Some(account);
        self
    }

    /// Report `connectors` as the connectors this system can install,
    /// instead of the catalog's for this system.
    #[must_use]
    pub fn with_installable_connectors(mut self, connectors: Vec<InstallCommand>) -> Self {
        self.installable = Some(connectors);
        self
    }
}

impl LoopbackExtension for WebappBridge {
    fn telemetry_rows(
        &self,
        counts: &meshy_dcc_gateway::telemetry::Counters,
    ) -> Vec<(&'static str, serde_json::Value)> {
        usage::rows(counts)
    }

    fn local_import(&self, event: meshy_dcc_gateway::import::ImportEvent<'_>) {
        usage::local(event);
    }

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
        .accepting_urls(false)
        .expecting_tickets()
        .non_interactive()
        .with_observer(usage::website);
        let account = self.account.clone().unwrap_or_else(|| context.account());
        if self.import_enabled {
            context.register_activity_probe(service.activity_probe());
            context.register_activity_probe(account.activity_probe());
        }
        let gateway = context.gateway_info();
        let status = StatusState {
            core_version: gateway.version,
            ui_url: gateway.management_page_url,
            import_enabled: self.import_enabled,
            service: service.clone(),
            account,
            installable: self.installable.clone(),
        };
        Router::new()
            .route("/status", routing::get(handle_status))
            .with_state(status)
            .merge(api::routes(service, self.import_enabled))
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
    ui_url: Option<String>,
    import_enabled: bool,
    service: ImportService,
    account: GatewayAccount,
    /// Replaces the catalog's connectors for this system.
    installable: Option<Vec<InstallCommand>>,
}

/// `GET /webapp/v1/status`: always `200`, whether website imports are on or
/// off. Reads only memory and local files (the instance registry, install
/// receipts, the saved catalog, the credential file) and, for an installed DCC
/// that could be started, the running processes: no network, no token
/// refresh, no credential lock. The only waits are the gateway's loopback
/// readiness probe of instances that are starting, 2 seconds at most in all,
/// and the list of processes, 300 ms at most every 2 seconds.
async fn handle_status(State(state): State<StatusState>) -> Response {
    let mut targets = state.service.targets().await;
    if let Some(installable) = &state.installable {
        targets.install_commands.clone_from(installable);
    }
    let account = state.account.sign_in_states();
    let payload = StatusResponse {
        protocol_version: WEBAPP_PROTOCOL_VERSION,
        core_version: state.core_version.clone(),
        ui_url: state.ui_url.clone(),
        account_connected: account.stored == AccountState::SignedIn,
        account_state: account.usable,
        dccs: dcc_statuses(state.import_enabled, &targets),
    };
    (StatusCode::OK, Json(payload)).into_response()
}
