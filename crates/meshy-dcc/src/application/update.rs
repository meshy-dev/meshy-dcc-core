//! Binary update service for `meshy-dcc`: shared check/apply logic lives in
//! `meshy_dcc_ops::update`, while CLI cache refresh and local gateway restart
//! remain here.

pub use meshy_dcc_ops::update::{
    CLI_BINARY_NAME, CLI_VERSION, FAILURE_RETRY_INTERVAL_SECS, SERVER_BINARY_NAME,
    SUCCESS_CHECK_INTERVAL_SECS, StageTarget, UpdateService, apply_checked_update, mark_cached,
    package_managed_payload, stage_server_update_from_check,
};

mod cache;
mod gateway_restart;

pub use cache::{
    cached_cli_update, is_background_refresh, just_applied_status, record_cli_update,
    spawn_cli_update_refresh, update_checks_turned_off,
};
#[cfg(target_os = "macos")]
pub use gateway_restart::service_install_stops_gateway;
pub use gateway_restart::{restart_local_gateway, restart_local_gateway_with};
