//! Scoped `/webapp/v1/*` sub-router for Meshy webapp Send To integration.
//!
//! Architecture:
//! - Isolated Origin/CORS middleware (`cors.rs`) mounted exclusively on `/webapp/v1/*`,
//!   leaving global `origin_guard.rs` strictly loopback-only for `/mcp`, `/v1/*`,
//!   `/admin/*`, and `/marketplace/ws`.
//! - Controlled HTTPS asset download + SHA-256 + safe zip staging (`asset_fetcher.rs`).
//! - Narrow `TargetSource` + `ImportExecutor` traits (`traits.rs`) backed by native
//!   `CoreAdapterExecutor` (`core_adapter.rs`) and opt-in pluggable `LegacyBridgeExecutor`
//!   (`legacy_bridge.rs`).
//! - Bounded async job store supporting `needs_action` conflict resolution without
//!   re-downloading (`jobs.rs`).
//! - Atomic runtime port discovery file `~/.meshy-dcc/gateway.json` (`discovery_file.rs`).

pub mod asset_fetcher;
pub mod core_adapter;
pub mod cors;
pub mod discovery_file;
pub mod handlers;
pub mod jobs;
pub mod legacy_bridge;
pub mod traits;
pub mod types;

#[cfg(test)]
mod contract_tests;
#[cfg(test)]
mod tests;

use axum::{Router, middleware, routing};
use tower_http::limit::RequestBodyLimitLayer;

use crate::gateway::state::GatewayState;

use self::asset_fetcher::AssetFetcher;
use self::core_adapter::CoreAdapterExecutor;
use self::cors::webapp_origin_cors_middleware;
use self::handlers::{
    handle_get_job, handle_import, handle_resolve_job, handle_status, handle_targets,
};
use self::jobs::WebappJobStore;
use self::legacy_bridge::LegacyBridgeExecutor;
use self::types::{DEFAULT_GATEWAY_PORT, ServiceMode};

/// Default request body cap for `/webapp/v1/*` JSON control payloads (1 MiB).
const WEBAPP_JSON_BODY_LIMIT: usize = 1024 * 1024;

/// Turns on imports started from the Meshy website (`/webapp/v1/import` and
/// `meshy-dcc://import` links). Off unless set to `1`, `true`, `yes` or `on`.
pub const WEBAPP_IMPORT_ENV: &str = "MESHY_DCC_WEBAPP_IMPORT";

/// Error code returned while website imports are off.
pub const IMPORT_NOT_ENABLED: &str = "import_not_enabled";

/// Message returned while website imports are off.
pub const IMPORT_NOT_ENABLED_MESSAGE: &str = "Importing from the Meshy website is turned off in this version of Meshy DCC. To turn it on, start the gateway with MESHY_DCC_WEBAPP_IMPORT=1.";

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

/// Shared state for the `/webapp/v1/*` sub-router.
#[derive(Clone)]
pub struct WebappState {
    pub gateway: GatewayState,
    pub core_executor: CoreAdapterExecutor,
    pub legacy_executor: LegacyBridgeExecutor,
    pub asset_fetcher: AssetFetcher,
    pub jobs: WebappJobStore,
    pub port_conflict_fallback_override: Option<bool>,
    /// Imports from the website ([`WEBAPP_IMPORT_ENV`]); off by default.
    pub import_enabled: bool,
}

impl WebappState {
    #[must_use]
    pub fn from_gateway(gateway: GatewayState) -> Self {
        let core_executor = CoreAdapterExecutor::new(gateway.clone());
        let legacy_executor = LegacyBridgeExecutor::from_env();
        Self {
            gateway,
            core_executor,
            legacy_executor,
            asset_fetcher: AssetFetcher::new(),
            jobs: WebappJobStore::new(),
            port_conflict_fallback_override: None,
            import_enabled: webapp_import_enabled_from_env(),
        }
    }

    #[must_use]
    pub fn service_mode(&self) -> ServiceMode {
        if self.gateway.gateway_persist || self.gateway.adapter_dcc.as_deref() == Some("gateway") {
            ServiceMode::Daemon
        } else {
            ServiceMode::Ephemeral
        }
    }

    #[must_use]
    pub fn port_conflict_fallback(&self) -> bool {
        if let Some(override_val) = self.port_conflict_fallback_override {
            return override_val;
        }
        self.gateway.own_port != 0 && self.gateway.own_port != DEFAULT_GATEWAY_PORT
    }
}

/// Build the isolated `/webapp/v1` sub-router (mounted via `.nest("/webapp/v1", ...)`).
///
/// Applies its own scoped Origin/CORS + Private Network Access middleware and
/// request body limit without relaxing the global loopback-only `origin_guard`.
pub fn build_webapp_subrouter(state: WebappState, max_body_bytes: usize) -> Router {
    let limit = max_body_bytes.clamp(16 * 1024, WEBAPP_JSON_BODY_LIMIT);
    Router::new()
        .route("/status", routing::get(handle_status))
        .route("/targets", routing::get(handle_targets))
        .route("/import", routing::post(handle_import))
        .route("/jobs/{job_id}", routing::get(handle_get_job))
        .route("/jobs/{job_id}/resolve", routing::post(handle_resolve_job))
        .with_state(state)
        .layer(RequestBodyLimitLayer::new(limit))
        .layer(middleware::from_fn(webapp_origin_cors_middleware))
}

#[cfg(test)]
mod switch_tests {
    use super::import_enabled_from;

    #[test]
    fn website_imports_are_off_unless_turned_on() {
        for off in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("no"),
            Some("off"),
            Some("2"),
        ] {
            assert!(!import_enabled_from(off), "{off:?}");
        }
        for on in ["1", "true", "TRUE", "yes", "on", " On "] {
            assert!(import_enabled_from(Some(on)), "{on}");
        }
    }
}
