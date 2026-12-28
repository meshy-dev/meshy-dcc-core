//! Consolidated integration test suite for `meshy-dcc`.

mod support;

mod cli_auto_gateway;
#[cfg(feature = "meshy-cloud")]
mod cli_cloud_account;
mod cli_curated_install_e2e;
mod cli_doctor_e2e;
mod cli_e2e;
#[cfg(unix)]
mod cli_host_package_e2e;
mod cli_install_catalog_validation;
mod cli_install_e2e;
mod cli_install_policy_e2e;
mod cli_launch_ownership;
mod cli_lifecycle_inspection;
mod cli_lint_e2e;
mod cli_marketplace_e2e;
mod cli_marketplace_install_e2e;
mod cli_multicall_e2e;
mod cli_read_only_staged_update;
#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "gateway"))]
mod cli_registered_service;
mod cli_registry_dir_e2e;
mod cli_report_e2e;
mod cli_start_instance_outcomes;
mod cli_telemetry_e2e;
mod cli_transport_e2e;
mod cli_update_e2e;
mod discovery_cli_e2e;
mod discovery_decision_contract;
mod feedback_cli_e2e;
mod install_planner;
#[cfg(feature = "gateway")]
mod local_requests_skip_the_proxy;
