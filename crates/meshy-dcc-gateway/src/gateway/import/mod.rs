//! The import service: put a Meshy CDN asset into one exact live DCC instance.
//!
//! Lists import targets (live instances and installed hosts), validates a
//! request, picks exactly one instance (or starts an installed host the user
//! confirmed), redeems the request's import ticket with the local Meshy
//! account, downloads and stages the asset through `meshy-dcc-cloud`, calls
//! the scene import tool the instance's connector declared
//! (`capabilities.scene_import`) with a `meshy_dcc_core.asset_import` v1
//! request, and tracks the work as a job that a `needs_action` answer can
//! resume without downloading again. A ticket job whose account cannot
//! redeem the ticket waits for a new sign-in (`awaiting_account`); a job can
//! be cancelled until its import call starts.
//!
//! It reaches the gateway only through [`ImportHost`]. [`import_routes`] serves
//! it over HTTP; the management API mounts it at `/admin/api/imports` and an
//! extension can mount it through [`crate::gateway::ExtensionContext::import_service`].

#[cfg(test)]
mod account_wait_tests;
mod catalog;
mod executor;
mod host;
mod http;
mod installed;
mod jobs;
mod launch;
#[cfg(test)]
mod redeem_retry_tests;
#[cfg(test)]
mod scene_import_tests;
mod scrub;
mod service;
mod staging;
mod targets;
#[cfg(test)]
pub(crate) mod test_logs;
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
pub use http::{
    IMPORT_JSON_BODY_LIMIT, ImportGate, import_body_limit, import_cancel_routes, import_routes,
    json_object,
};
pub use installed::dcc_key;
pub use jobs::AwaitingImport;
#[cfg(test)]
pub(crate) use service::SUBMIT_HOLD;
pub use service::{GatewayImports, ImportRejection, ImportService, ResolveOutcome};
pub use types::*;

pub use meshy_dcc_cloud::asset::AssetFetcher;

/// The longest a job runs apart from Meshy preparing its file
/// ([`PREPARE_LIMIT`]), waiting for a Meshy account ([`ACCOUNT_WAIT_LIMIT`])
/// and a decision it waits for: starting the host and waiting for its
/// declaration, redeeming and downloading with retries (also across waits for
/// an account), and the import call. A client that waits for a job at least
/// this long never gives up on a job the gateway still runs.
pub const JOB_LIMIT_WITHOUT_PREPARING: std::time::Duration = jobs::LAUNCH_START_TIMEOUT
    .saturating_add(jobs::LAUNCH_REGISTRATION_TIMEOUT)
    .saturating_add(jobs::DOWNLOAD_TIMEOUT)
    .saturating_add(executor::IMPORT_CALL_BUDGET);

/// How long Meshy may prepare a ticket's file, from its first `preparing`
/// answer, in all: a job that waited for an account redeems its ticket from
/// the start and prepares on what is left; the wait does not count.
pub const PREPARE_LIMIT: std::time::Duration = jobs::PREPARE_TIMEOUT;

/// How long a job may wait for a usable Meshy account, in all.
pub const ACCOUNT_WAIT_LIMIT: std::time::Duration = jobs::ACCOUNT_TIMEOUT;

#[cfg(test)]
mod limit_tests {
    /// The management page waits for a job as long as these limits allow
    /// (`admin-ui/src/features/product/api.ts`); change it with them.
    #[test]
    fn the_management_page_knows_the_job_limits() {
        assert_eq!(
            super::JOB_LIMIT_WITHOUT_PREPARING.as_secs(),
            90 + 90 + 300 + 120
        );
        assert_eq!(super::PREPARE_LIMIT.as_secs(), 600);
        assert_eq!(super::ACCOUNT_WAIT_LIMIT.as_secs(), 600);
    }
}
