//! The Meshy website's Send To entry point: `/webapp/v1/*` on the gateway's
//! loopback listener.
//!
//! The website asks the local gateway for import targets and sends it a Meshy
//! CDN URL to import into one exact DCC instance. This crate owns only what is
//! specific to that browser entry point:
//!
//! - the routes under `/webapp/v1` and `GET /webapp/v1/status`;
//! - the website Origin, CORS and Private Network Access rules (`cors`);
//! - the switch that turns website imports on (`MESHY_DCC_WEBAPP_IMPORT`).
//!
//! The import itself (targets, validation, download, jobs, conflict
//! resolution) is the gateway's import service, reached through
//! [`ExtensionContext::import_service`]. The routes are served with the same
//! request and response shapes as the management page's `/admin/api/imports`.
//!
//! A binary that wants the entry point calls [`register`] once at startup,
//! before it starts a gateway.

mod cors;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, middleware, routing};
use serde::{Deserialize, Serialize};
use tower_http::limit::RequestBodyLimitLayer;

use meshy_dcc_gateway::import::{
    IMPORT_PROTOCOL_VERSION, ImportErrorResponse, ImportGate, ImportService, import_routes,
};
use meshy_dcc_gateway::{
    ExtensionContext, GatewayInfo, LoopbackExtension, register_loopback_extension,
};

pub use cors::{BUILTIN_WEBAPP_ORIGINS, WEBAPP_ALLOWED_ORIGINS_ENV, webapp_origin_allowed};

/// Where the routes are nested on the gateway.
pub const WEBAPP_MOUNT_PREFIX: &str = "/webapp/v1";

/// Turns on imports started from the Meshy website (`/webapp/v1/import`).
/// Off unless set to `1`, `true`, `yes` or `on`.
pub const WEBAPP_IMPORT_ENV: &str = "MESHY_DCC_WEBAPP_IMPORT";

/// Error code returned while website imports are off.
pub const IMPORT_NOT_ENABLED: &str = "import_not_enabled";

/// Message returned while website imports are off.
pub const IMPORT_NOT_ENABLED_MESSAGE: &str = "Importing from the Meshy website is turned off in this version of Meshy DCC. To turn it on, start the gateway with MESHY_DCC_WEBAPP_IMPORT=1.";

/// Default gateway port; serving on another one means the default was taken.
const DEFAULT_GATEWAY_PORT: u16 = 19765;

/// Largest JSON control payload accepted on `/webapp/v1/*` (1 MiB).
const WEBAPP_JSON_BODY_LIMIT: usize = 1024 * 1024;

/// Whether [`WEBAPP_IMPORT_ENV`] turns website imports on.
#[must_use]
pub fn webapp_import_enabled_from_env() -> bool {
    import_enabled_from(std::env::var(WEBAPP_IMPORT_ENV).ok().as_deref())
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
    import_service: Option<ImportService>,
}

impl WebappBridge {
    /// Website imports on or off as [`WEBAPP_IMPORT_ENV`] says.
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(webapp_import_enabled_from_env())
    }

    /// Website imports on (`true`) or off.
    #[must_use]
    pub fn new(import_enabled: bool) -> Self {
        Self {
            import_enabled,
            import_service: None,
        }
    }

    /// Import through `service` instead of a new import service of the
    /// gateway that mounts the routes.
    #[must_use]
    pub fn with_import_service(mut self, service: ImportService) -> Self {
        self.import_service = Some(service);
        self
    }
}

impl LoopbackExtension for WebappBridge {
    fn mount_prefix(&self) -> &str {
        WEBAPP_MOUNT_PREFIX
    }

    fn router(&self, context: &ExtensionContext) -> Router {
        let service = self
            .import_service
            .clone()
            .unwrap_or_else(|| context.import_service());
        let gate: Option<ImportGate> = if self.import_enabled {
            context.register_activity_probe(service.activity_probe());
            None
        } else {
            Some(Arc::new(|| Some(import_not_enabled())))
        };
        let status = StatusState {
            gateway: context.gateway_info(),
            import_enabled: self.import_enabled,
            ui_url: service.ui_url(),
        };
        let limit = context
            .body_max_bytes()
            .clamp(16 * 1024, WEBAPP_JSON_BODY_LIMIT);
        Router::new()
            .route("/status", routing::get(handle_status))
            .with_state(status)
            .merge(import_routes(service, WEBAPP_MOUNT_PREFIX, gate))
            .layer(RequestBodyLimitLayer::new(limit))
            .layer(middleware::from_fn_with_state(
                context.clone(),
                cors::webapp_origin_cors_middleware,
            ))
    }
}

/// How the gateway service is currently running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceMode {
    Daemon,
    Ephemeral,
}

/// Response for `GET /webapp/v1/status`.
///
/// Intentionally omits filesystem paths, OS usernames, and telemetry install IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResponse {
    pub protocol_version: u32,
    pub core_version: String,
    pub service_mode: ServiceMode,
    /// Always `false`; kept so the response keeps its shape.
    pub legacy_bridge_compat: bool,
    pub port_conflict_fallback: bool,
    /// Whether `/webapp/v1/import` accepts imports; off by default.
    pub import_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_url: Option<String>,
}

#[derive(Clone)]
struct StatusState {
    gateway: GatewayInfo,
    import_enabled: bool,
    ui_url: Option<String>,
}

async fn handle_status(State(state): State<StatusState>) -> Response {
    let gateway = &state.gateway;
    let service_mode = if gateway.persistent || gateway.standalone {
        ServiceMode::Daemon
    } else {
        ServiceMode::Ephemeral
    };
    let payload = StatusResponse {
        protocol_version: IMPORT_PROTOCOL_VERSION,
        core_version: gateway.version.clone(),
        service_mode,
        legacy_bridge_compat: false,
        port_conflict_fallback: gateway.port != 0 && gateway.port != DEFAULT_GATEWAY_PORT,
        import_enabled: state.import_enabled,
        ui_url: state.ui_url.clone(),
    };
    (StatusCode::OK, Json(payload)).into_response()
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
