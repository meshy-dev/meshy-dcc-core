//! The import service: put a Meshy CDN asset into one exact live DCC instance.
//!
//! Lists import targets (live instances and installed hosts), validates a
//! request, picks exactly one instance (or starts an installed host the user
//! confirmed), redeems the request's import ticket with the local Meshy
//! account, downloads and stages the asset through `meshy-dcc-cloud`, calls
//! the scene import tool the instance's connector declared
//! (`capabilities.scene_import`) with a `meshy_dcc_core.asset_import` v1
//! request, and tracks the work as a job that a `needs_action` answer can
//! resume without downloading again.
//!
//! It reaches the gateway only through [`ImportHost`]. [`import_routes`] serves
//! it over HTTP; the management API mounts it at `/admin/api/imports` and an
//! extension can mount it through [`crate::gateway::ExtensionContext::import_service`].

mod catalog;
mod executor;
mod host;
mod http;
mod installed;
mod jobs;
mod launch;
#[cfg(test)]
mod scene_import_tests;
mod scrub;
mod service;
mod staging;
mod targets;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod ticket_tests;
pub mod types;

pub use catalog::{connector_install_command, install_command};
pub use executor::{ImportOutcome, parse_import_result};
pub use host::{GatewayImportHost, HostError, ImportHost, IndexedTool, InstalledHostsProvider};
pub use http::{IMPORT_JSON_BODY_LIMIT, ImportGate, import_body_limit, import_routes, json_object};
pub use installed::dcc_key;
pub use service::{ImportRejection, ImportService, ResolveOutcome};
pub use types::*;

pub use meshy_dcc_cloud::asset::AssetFetcher;
