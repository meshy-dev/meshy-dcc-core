//! Gateway module — first-wins port competition, instance registry, and HTTP routing.
//!
//! When `McpHttpConfig::gateway_port > 0`, `McpHttpServer::start()` will attempt to
//! become the gateway by binding the well-known gateway port. The first process to
//! bind wins; subsequent processes register themselves as plain DCC instances.
//!
//! # Quick start (Rust)
//!
//! The gateway is started transparently by the embedded MCP HTTP server:
//!
//! ```rust,ignore
//! // This example runs in the context of the `meshy-dcc-http` crate,
//! // which owns `McpHttpConfig` / `McpHttpServer`. `meshy-dcc-gateway`
//! // itself only exposes the low-level `GatewayConfig` / `GatewayRunner`
//! // primitives — see `meshy_dcc_gateway::gateway::{GatewayConfig,
//! // GatewayRunner}` for the direct API.
//! use meshy_dcc_http::{McpHttpConfig, McpHttpServer};
//! use meshy_dcc_actions::ToolRegistry;
//! use std::sync::Arc;
//!
//! # #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let registry = Arc::new(ToolRegistry::new());
//! let config = McpHttpConfig::default()
//!     .with_port(0)
//!     .with_name("maya")
//!     .with_dcc_type("maya")
//!     .with_gateway(19765);
//!
//! let handle = McpHttpServer::new(registry, config).start().await?;
//! println!("is_gateway = {}", handle.is_gateway);
//! # Ok(())
//! # }
//! ```

#[cfg(feature = "import")]
pub mod account;
pub(crate) mod agent_telemetry;
pub mod aggregator;
pub mod backend_client;
pub(crate) mod caller_attribution;
pub mod capability;
#[allow(clippy::result_large_err)]
// ServiceError carries disambiguation candidates (#1076 backend attachment)
pub mod capability_service;
#[cfg(all(feature = "admin", feature = "import"))]
pub mod connect;
pub mod discovery_file;
pub mod event_log;
pub mod extension;
pub mod handlers;
pub mod http_limits;
pub mod http_registration;
pub use meshy_dcc_gateway_ensure::idle_timeout;
#[cfg(feature = "import")]
pub mod import;
pub(crate) mod instance_context;
pub mod instance_diagnostics;
mod lease_guard;
pub mod mdns_registration;
pub mod middleware;
pub mod native_resources;
pub mod openapi;
pub mod origin_guard;
pub(crate) mod port_recovery;
pub mod proxy;
#[cfg(feature = "admin")]
pub mod record_replay;
pub mod relay_registration;
pub(crate) mod request_meta;
pub mod resilience;
pub(crate) mod response_codec;
pub(crate) mod rest_openapi;
mod rest_openapi_feedback;
pub mod router;
pub mod search_telemetry;
pub mod security;
pub mod sse_subscriber;
pub mod state;
pub mod telemetry;
pub mod tools;
pub mod traffic;
#[cfg(feature = "self-update")]
pub(crate) mod update_manifest;

pub use caller_attribution::ClientAttributionStore;
pub use extension::{
    ActivityProbe, ExtensionContext, GatewayInfo, LoopbackExtension, register_loopback_extension,
};
pub use meshy_dcc_gateway_core::policy::{
    GatewayPolicy, GatewayPolicyDenial, GatewayPolicyDenyReason, GatewayPolicyOperation,
};
pub use middleware::MiddlewareChain;
pub use security::{AuthError, GatewayAuth, GatewayAuthToken};

pub mod metrics;

pub mod admin;
pub mod skill_paths;

pub use skill_paths::SkillPathEntry;

pub use router::{build_gateway_router, build_gateway_router_with_admin};
pub use state::{GatewayState, ResolveInstanceError, entry_to_json};

// Strategy-pattern seam for search scoring (issue #765).
pub use capability::{
    ExactScorer, FuzzyScorer, Scorer, ScorerFactory, SearchMode, SearchQuery, StrategyExactScorer,
    StrategyFuzzyScorer, StrategyScorer, SubstringScorer,
};

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Snapshot of live DCC instance metadata returned by [`MetadataProvider`].
///
/// Supports both single-document DCCs (Maya, Blender — only `scene` changes)
/// and multi-document DCCs (Photoshop, After Effects — also `documents` list).
#[derive(Debug, Clone, Default)]
pub struct LiveSnapshot {
    /// Currently active/focused scene or document path.
    pub scene: Option<String>,
    /// DCC application version string.
    pub version: Option<String>,
    /// All open documents. Empty preserves the existing document list.
    pub documents: Vec<String>,
    /// Human-readable instance label (e.g. `"PS-Marketing"`).
    pub display_name: Option<String>,
    /// Arbitrary string metadata to merge into the FileRegistry row.
    pub metadata: HashMap<String, String>,
    /// Arbitrary JSON-typed extras to merge into the FileRegistry row.
    ///
    /// Same purpose as `metadata` but type-preserving: numbers, booleans and
    /// nested containers round-trip as JSON. `Value::Null` removes the key
    /// (issue #2500).
    pub extras: HashMap<String, serde_json::Value>,
}

/// Closure type for supplying live instance metadata to the heartbeat task.
///
/// Called on every heartbeat tick; the returned [`LiveSnapshot`] is applied to
/// `FileRegistry` in one write transaction.
pub type MetadataProvider = Arc<dyn Fn() -> LiveSnapshot + Send + Sync>;

use tokio::sync::{RwLock, broadcast, watch};
use tokio::task::AbortHandle;

use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::{
    GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry, ServiceKey, ServiceSnapshot,
};

mod bind;
mod config;
mod handle;
mod runner;
mod sentinel;
mod tasks;
#[cfg(test)]
mod tasks_tests;
mod version;

pub(crate) use bind::try_bind_port_opt;
pub use config::{AdminPersistConfig, GatewayConfig, RelaySourceConfig};
pub use handle::ElectionOutcome;
pub use handle::GatewayHandle;
pub use runner::GatewayRunner;
pub use sentinel::{has_newer_sentinel, is_own_instance};
pub(crate) use tasks::start_gateway_tasks;
pub use version::{ElectionInfo, STANDALONE_GATEWAY_DCC, is_newer_election, is_newer_version};

#[cfg(test)]
pub(crate) use tasks::self_probe_listener;
#[cfg(test)]
pub(crate) use version::parse_semver;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod tools_tests;

pub(crate) mod lifecycle;
