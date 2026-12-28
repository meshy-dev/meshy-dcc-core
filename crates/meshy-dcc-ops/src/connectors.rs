//! Shared connector catalog listing and installation execution services.
//!
//! Backed by `meshy-dcc-lifecycle`'s `InstallService` and install receipts,
//! offloading synchronous catalog parsing, filesystem discovery, and blocking
//! installation work onto `tokio::task::spawn_blocking`.

mod inventory;
// Project discovery is used only by the local admin page.
#[cfg(any(test, feature = "rusqlite"))]
pub mod projects;
pub mod usage;

use std::path::{Path, PathBuf};

use anyhow::Context;
use meshy_dcc_lifecycle::application::gateway_ensure;
use meshy_dcc_lifecycle::application::install::{InstallExecutionReport, InstallService, receipt};
use meshy_dcc_lifecycle::application::local_registry::list_local_instances;
use meshy_dcc_lifecycle::domain::install::{InstallPlan, InstallRequest};
use serde_json::Value;

/// Environment variable toggling offline mode for connector catalog listing
/// and installation, matching `meshy-dcc dcc-types --offline` and
/// `meshy-dcc install --offline`.
pub const INSTALL_OFFLINE_ENV: &str = "MESHY_DCC_INSTALL_OFFLINE";

/// Parse `MESHY_DCC_INSTALL_OFFLINE` using the same boolean semantics as the
/// `meshy-dcc` CLI (`clap`'s `BoolishValueParser`: `true`, `1`, `off`, ...).
pub fn parse_install_offline(raw: &str) -> Result<bool, String> {
    gateway_ensure::boolish(raw).ok_or_else(|| {
        format!("invalid value '{raw}' for {INSTALL_OFFLINE_ENV} (expected 'true' or 'false')")
    })
}

/// Read `MESHY_DCC_INSTALL_OFFLINE` from the process environment using the
/// same boolean semantics as `meshy-dcc dcc-types` and `meshy-dcc install`.
pub fn install_offline_from_env() -> Result<bool, String> {
    match std::env::var(INSTALL_OFFLINE_ENV) {
        Ok(value) => parse_install_offline(&value),
        Err(std::env::VarError::NotPresent) => Ok(false),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!(
            "invalid non-UTF-8 value for {INSTALL_OFFLINE_ENV} (expected 'true' or 'false')"
        )),
    }
}

fn non_empty_env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn non_empty_env_string(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Read `MESHY_DCC_CATALOG_PATH` if set and non-empty.
#[must_use]
pub fn catalog_path_from_env() -> Option<PathBuf> {
    non_empty_env_path("MESHY_DCC_CATALOG_PATH")
}

/// Read `MESHY_DCC_INSTALL_PYTHON` if set and non-empty.
#[must_use]
pub fn install_python_from_env() -> Option<String> {
    non_empty_env_string("MESHY_DCC_INSTALL_PYTHON")
}

/// Read `MESHY_DCC_DCC_PATH` if set and non-empty.
#[must_use]
pub fn dcc_path_from_env() -> Option<PathBuf> {
    non_empty_env_path("MESHY_DCC_DCC_PATH")
}

/// Read `MESHY_DCC_PLUGIN_SOURCE` if set and non-empty.
#[must_use]
pub fn plugin_source_from_env() -> Option<PathBuf> {
    non_empty_env_path("MESHY_DCC_PLUGIN_SOURCE")
}

/// Read `MESHY_DCC_ADOBE_DEBUG_ROOT` if set and non-empty.
#[must_use]
pub fn adobe_debug_root_from_env() -> Option<PathBuf> {
    non_empty_env_path("MESHY_DCC_ADOBE_DEBUG_ROOT")
}

/// List catalog connector types with installed receipts, or inspect discovery
/// for a single `dcc_type`, returning the shared JSON contract for
/// `meshy-dcc dcc-types` and `GET /admin/api/connectors`.
pub async fn list_dcc_types(
    catalog: Option<&Path>,
    dcc_type: Option<&str>,
    offline: bool,
    project: Option<&Path>,
) -> anyhow::Result<Value> {
    list(catalog, dcc_type, offline, project, false).await
}

/// Same inventory and receipts as the CLI, with read-only availability details.
pub async fn list_connectors(catalog: Option<&Path>, offline: bool) -> anyhow::Result<Value> {
    list(catalog, None, offline, None, true).await
}

async fn list(
    catalog: Option<&Path>,
    dcc_type: Option<&str>,
    offline: bool,
    project: Option<&Path>,
    availability: bool,
) -> anyhow::Result<Value> {
    let service = if catalog.is_some() {
        InstallService::bundled()
    } else {
        InstallService::refreshed(offline).await
    };
    let catalog = catalog.map(Path::to_path_buf);
    let dcc_type = dcc_type.map(str::to_owned);
    let project = project.map(Path::to_path_buf);

    tokio::task::spawn_blocking(move || {
        let catalog_ref = catalog.as_deref();
        let mut output = if let Some(dcc_type) = dcc_type.as_deref() {
            let inventory = gateway_ensure::default_registry_dir()
                .and_then(list_local_instances)
                .ok();
            serde_json::to_value(service.discovery_decision(
                catalog_ref,
                dcc_type,
                inventory.as_ref(),
                project.as_deref(),
            ))
            .context("failed to serialize connector discovery decision")?
        } else {
            let types = if availability {
                service.connector_types(catalog_ref)?
            } else {
                service.dcc_types(catalog_ref)?
            };
            let mut output =
                serde_json::to_value(types).context("failed to serialize dcc-types output")?;
            output["disk_versions"] = inventory::disk_versions();
            output["installed"] =
                serde_json::to_value(inventory::present_receipts(receipt::list()))
                    .context("failed to serialize installed receipts")?;
            output
        };
        output["catalog"] = serde_json::to_value(service.catalog_provenance(catalog_ref))
            .context("failed to serialize catalog provenance")?;
        Ok(output)
    })
    .await
    .context("connector catalog task failed")?
}

/// Build an install plan without modifying the system.
pub async fn plan_connector_install(
    request: InstallRequest,
    offline: bool,
) -> anyhow::Result<InstallPlan> {
    let service = if request.catalog_path.is_some() {
        InstallService::bundled()
    } else {
        InstallService::refreshed(offline).await
    };
    tokio::task::spawn_blocking(move || service.plan(request).map_err(anyhow::Error::from))
        .await
        .context("connector install plan task failed")?
}

/// Execute a connector install request and persist its receipt on success.
///
/// Always returns the structured `InstallExecutionReport` contract shared by
/// `meshy-dcc install --execute --json` and `POST /admin/api/connectors/install`.
pub async fn execute_connector_install(
    request: InstallRequest,
    offline: bool,
    skip_confirmation: bool,
) -> anyhow::Result<InstallExecutionReport> {
    let service = if request.catalog_path.is_some() {
        InstallService::bundled()
    } else {
        InstallService::refreshed(offline).await
    };
    let receipt_project: Option<PathBuf> = request.project.clone();
    tokio::task::spawn_blocking(move || {
        let mut report = service.execute(request, skip_confirmation);
        report.receipt_path = receipt::record(&report, receipt_project.as_deref())
            .map(|path| path.display().to_string());
        report
    })
    .await
    .context("connector install task failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn list_dcc_types_offline_returns_bundled_catalog_and_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("install-catalog.json");
        let data = dir.path().join("data");
        let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
            ("MESHY_DCC_INSTALL_CACHE", Some(cache.to_str().unwrap())),
            ("MESHY_DCC_DATA_DIR", Some(data.to_str().unwrap())),
        ]);
        let payload = list_dcc_types(None, None, true, None).await.unwrap();
        assert!(payload["dcc_types"].is_array());
        assert!(!payload["dcc_types"].as_array().unwrap().is_empty());
        assert!(payload["installed"].is_array());
        assert!(payload["catalog"].is_object());
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn execute_connector_install_returns_report_for_unknown_connector() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("install-catalog.json");
        let data = dir.path().join("data");
        let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
            ("MESHY_DCC_INSTALL_CACHE", Some(cache.to_str().unwrap())),
            ("MESHY_DCC_DATA_DIR", Some(data.to_str().unwrap())),
        ]);
        let request = InstallRequest {
            dcc_type: "nonexistent_connector_xyz".into(),
            version: None,
            catalog_path: None,
            python: None,
            dcc_path: None,
            plugin_source: None,
            adobe_debug_root: None,
            project: None,
        };
        let report = execute_connector_install(request, true, true)
            .await
            .unwrap();
        assert_eq!(report.status, "failed");
        assert!(report.exit_code != 0);
    }

    #[test]
    fn install_offline_env_matches_cli_boolean_semantics() {
        let _unset = meshy_dcc_test_utils::EnvVarGuard::set(INSTALL_OFFLINE_ENV, None);
        assert_eq!(install_offline_from_env(), Ok(false));
        drop(_unset);

        let _true = meshy_dcc_test_utils::EnvVarGuard::set(INSTALL_OFFLINE_ENV, Some("true"));
        assert_eq!(install_offline_from_env(), Ok(true));
        drop(_true);

        for (value, offline) in [("1", true), ("0", false)] {
            let _guard = meshy_dcc_test_utils::EnvVarGuard::set(INSTALL_OFFLINE_ENV, Some(value));
            assert_eq!(install_offline_from_env(), Ok(offline), "{value}");
        }

        let _false = meshy_dcc_test_utils::EnvVarGuard::set(INSTALL_OFFLINE_ENV, Some("false"));
        assert_eq!(install_offline_from_env(), Ok(false));
        drop(_false);

        let _invalid = meshy_dcc_test_utils::EnvVarGuard::set(INSTALL_OFFLINE_ENV, Some("maybe"));
        assert!(install_offline_from_env().is_err());
    }
}
