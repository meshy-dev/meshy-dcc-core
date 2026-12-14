//! Shared connector catalog listing and installation execution services.
//!
//! Backed by `meshy-dcc-lifecycle`'s `InstallService` and install receipts,
//! offloading synchronous catalog parsing, filesystem discovery, and blocking
//! installation work onto `tokio::task::spawn_blocking`.

use std::path::{Path, PathBuf};

use anyhow::Context;
use meshy_dcc_lifecycle::application::gateway_ensure;
use meshy_dcc_lifecycle::application::install::{InstallExecutionReport, InstallService, receipt};
use meshy_dcc_lifecycle::application::local_registry::list_local_instances;
use meshy_dcc_lifecycle::domain::install::{InstallPlan, InstallRequest};
use serde_json::Value;

/// List catalog connector types with installed receipts, or inspect discovery
/// for a single `dcc_type`, returning the shared JSON contract for
/// `meshy-dcc dcc-types` and `GET /admin/api/connectors`.
pub async fn list_dcc_types(
    catalog: Option<&Path>,
    dcc_type: Option<&str>,
    offline: bool,
    project: Option<&Path>,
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
            let mut output = serde_json::to_value(service.dcc_types(catalog_ref)?)
                .context("failed to serialize dcc-types output")?;
            output["installed"] = serde_json::to_value(receipt::list())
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
}
