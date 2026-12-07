//! The import service: put a Meshy CDN asset into one exact live DCC instance.
//!
//! Lists import targets (live instances and installed hosts), validates a
//! request, picks exactly one instance (or starts an installed host the user
//! confirmed), downloads and stages the asset through `meshy-dcc-cloud`, calls
//! the instance's import tool, and tracks the work as a job that a
//! `needs_action` answer can resume without downloading again.
//!
//! It reaches the gateway only through [`ImportHost`]. [`import_routes`] serves
//! it over HTTP; the management API mounts it at `/admin/api/imports` and an
//! extension can mount it through [`crate::gateway::ExtensionContext::import_service`].

mod executor;
mod host;
mod http;
mod installed;
mod jobs;
mod launch;
mod service;
mod targets;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
#[cfg(test)]
mod tests;
pub mod types;

pub use host::{GatewayImportHost, HostError, ImportHost, IndexedTool, InstalledHostsProvider};
pub use http::{IMPORT_JSON_BODY_LIMIT, ImportGate, import_body_limit, import_routes};
pub use service::{ImportRejection, ImportService};
pub use types::*;

pub use meshy_dcc_cloud::asset::AssetFetcher;
