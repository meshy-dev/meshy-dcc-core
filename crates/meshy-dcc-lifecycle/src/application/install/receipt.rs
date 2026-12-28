//! Install receipts: one small JSON file per successful `install --execute`,
//! so `dcc-types` (and the admin UI behind it) can say which connectors are
//! installed, at which version and in which project.
//!
//! Receipts live under the Meshy DCC data directory, not the registry
//! directory, because the registry sits in the temp directory and is cleared.
//! A receipt records what this CLI installed; it is not a probe of the host.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::InstallExecutionReport;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallReceipt {
    pub dcc_type: String,
    pub adapter_version: String,
    pub core_version: String,
    /// Seconds since the Unix epoch.
    pub installed_at: u64,
    /// The project the adapter went into, for per-project adapters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    /// Where the connector's package was extracted. Usage telemetry sends a
    /// skill's name only when its folder is inside one of these. Absent for
    /// connectors the host installs itself (Blender's extension) and for
    /// receipts written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_dir: Option<PathBuf>,
}

fn receipts_dir() -> PathBuf {
    crate::domain::install::meshy_dcc_data_dir().join("installs")
}

/// One file per DCC, or per DCC and project, so a reinstall replaces it.
fn receipt_path(dir: &Path, dcc_type: &str, project: Option<&Path>) -> PathBuf {
    let name = match project {
        None => format!("{dcc_type}.json"),
        Some(project) => {
            let hash = Sha256::digest(project.to_string_lossy().as_bytes());
            let short: String = hash[..6].iter().map(|b| format!("{b:02x}")).collect();
            format!("{dcc_type}-{short}.json")
        }
    };
    dir.join(name)
}

/// Write the receipt for a successful report; returns where it went. The
/// receipt names `project` only when the install set it up.
pub fn record(report: &InstallExecutionReport, project: Option<&Path>) -> Option<PathBuf> {
    record_in(&receipts_dir(), report, project)
}

fn record_in(
    dir: &Path,
    report: &InstallExecutionReport,
    project: Option<&Path>,
) -> Option<PathBuf> {
    // `partial` is the normal outcome for host adapters: registering with the
    // gateway is deferred until the host starts.
    if !matches!(report.status.as_str(), "ok" | "partial") {
        return None;
    }
    let project = project.filter(|_| !report.installs_globally);
    let project = project.map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    let receipt = InstallReceipt {
        dcc_type: report.dcc_type.clone(),
        adapter_version: report.adapter_version.clone(),
        core_version: report.core_version.clone(),
        installed_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        project,
        package_dir: report
            .package_dir
            .as_ref()
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone())),
    };
    let path = receipt_path(dir, &receipt.dcc_type, receipt.project.as_deref());
    let write = || -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&receipt)?)?;
        fs::rename(&tmp, &path)
    };
    match write() {
        Ok(()) => Some(path),
        Err(error) => {
            // The install itself succeeded; a missing receipt only hides it from the UI.
            eprintln!(
                "warning: could not write install receipt {}: {error}",
                path.display()
            );
            None
        }
    }
}

/// Every receipt, oldest first. Unreadable files are skipped.
pub fn list() -> Vec<InstallReceipt> {
    list_in(&receipts_dir())
}

fn list_in(dir: &Path) -> Vec<InstallReceipt> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut receipts: Vec<InstallReceipt> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| serde_json::from_slice(&fs::read(entry.path()).ok()?).ok())
        .collect();
    if let Some(root) = dir
        .parent()
        .and_then(|data| data.join("adapters").canonicalize().ok())
    {
        for receipt in &mut receipts {
            if let Some(version) = extracted_version(receipt, &root) {
                receipt.adapter_version = version.to_owned();
            }
        }
    }
    receipts.sort_by_key(|receipt| receipt.installed_at);
    receipts
}

// Older receipts could record the requested version. The extraction path
// always used the catalog version. Correct the read view only, and only for
// a marked package in Core's <entry>/<version>/<archive stem> layout.
fn extracted_version<'a>(receipt: &'a InstallReceipt, root: &Path) -> Option<&'a str> {
    let package = receipt.package_dir.as_deref()?;
    let version_dir = package.parent()?;
    let entry = version_dir.parent()?;
    let version = version_dir.file_name()?.to_str()?;
    if version == receipt.adapter_version
        || entry.parent()? != root
        || entry.file_name()?.to_str()?.strip_prefix("meshy-dcc-")?
            != receipt.dcc_type.replace('_', "-")
        || semver::Version::parse(version).is_err()
        || package.canonicalize().ok()? != package
    {
        return None;
    }
    let marker = package
        .join(".meshy-dcc-package.sha256")
        .symlink_metadata()
        .ok()?;
    (marker.is_file() && marker.len() == 64).then_some(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(status: &str) -> InstallExecutionReport {
        let mut report: InstallExecutionReport = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "status": status, "dcc_type": "unity",
            "adapter_version": "0.1.0", "core_version": "0.2.0", "stage": "complete",
            "exit_code": 0, "steps": [],
            "rollback": {"attempted": false, "status": "not_attempted", "failure_count": 0},
            "next_steps": [], "receipt_path": null,
            "verify": {"directly_usable": false, "failure_stage": null, "failure_reason": null}
        }))
        .unwrap();
        report.status = status.into();
        report
    }

    #[test]
    fn records_successful_installs_once_per_dcc_and_project() {
        let dir = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        assert!(record_in(dir.path(), &report("failed"), None).is_none());

        let first = record_in(dir.path(), &report("ok"), Some(project.path())).unwrap();
        let again = record_in(dir.path(), &report("ok"), Some(project.path())).unwrap();
        assert_eq!(first, again, "a reinstall replaces the receipt");
        record_in(dir.path(), &report("partial"), None).unwrap();

        let receipts = list_in(dir.path());
        assert_eq!(receipts.len(), 2);
        assert!(receipts.iter().any(|r| r.project.is_none()));
        assert!(receipts.iter().all(|r| r.adapter_version == "0.1.0"));
    }

    /// `--project` may come with a connector that has since become global: a
    /// command shown before the catalog was refreshed.
    #[test]
    fn a_global_install_records_no_project_even_when_one_was_given() {
        use crate::domain::install::{InstallPlanner, InstallRequest};

        let project = tempfile::tempdir().unwrap();
        for (steps, per_project) in [("steps", false), ("project_steps", true)] {
            let entry = serde_json::from_value(serde_json::json!({
                "name": "meshy-dcc-unity", "description": "Unity adapter",
                "dcc": ["unity"], "tags": ["adapter"], "version": "1.0.0",
                "install": {
                    "type": "host-package",
                    "url": "https://example.invalid/unity.zip",
                    "sha256": "a".repeat(64),
                    "host": {"extract": true, (steps): [["{package_dir}/setup"]]}
                }
            }))
            .unwrap();
            let request = InstallRequest {
                dcc_type: "unity".into(),
                version: None,
                catalog_path: None,
                python: None,
                dcc_path: None,
                plugin_source: None,
                adobe_debug_root: None,
                project: Some(project.path().to_path_buf()),
            };
            let mut plan = InstallPlanner::plan(&[entry], request).unwrap();
            // Older plans could carry a caller override alongside the actual package.
            plan.version = Some("0.9.0".into());
            let mut report = super::super::execution_report_for_plan(&plan);
            report.status = "ok".into();
            report.package_dir = None;

            let dir = tempfile::tempdir().unwrap();
            record_in(dir.path(), &report, Some(project.path())).unwrap();
            let receipt = list_in(dir.path()).pop().unwrap();
            assert_eq!(receipt.project.is_some(), per_project, "{steps}");
            assert_eq!(receipt.adapter_version, "1.0.0");
        }
    }

    #[test]
    fn reads_the_version_of_a_managed_package_from_an_old_receipt() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("installs");
        let package = root
            .path()
            .join("adapters/meshy-dcc-maya/0.1.7/meshy-dcc-maya-windows-x64");
        fs::create_dir_all(&package).unwrap();
        let mut old = report("ok");
        old.dcc_type = "maya".into();
        old.adapter_version = "0.1.6".into();
        old.package_dir = Some(package.clone());
        let file = record_in(&dir, &old, None).unwrap();
        let original = fs::read(&file).unwrap();
        assert_eq!(list_in(&dir)[0].adapter_version, "0.1.6");
        let marker = package.join(".meshy-dcc-package.sha256");
        #[cfg(unix)]
        {
            let outside = root.path().join("outside");
            fs::write(&outside, "a".repeat(64)).unwrap();
            std::os::unix::fs::symlink(outside, &marker).unwrap();
            assert_eq!(list_in(&dir)[0].adapter_version, "0.1.6");
            fs::remove_file(&marker).unwrap();
        }
        fs::write(marker, "a".repeat(64)).unwrap();
        assert_eq!(list_in(&dir)[0].adapter_version, "0.1.7");
        assert_eq!(fs::read(file).unwrap(), original);

        let other = root.path().join("other/meshy-dcc-maya/0.1.7/package");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join(".meshy-dcc-package.sha256"), "a".repeat(64)).unwrap();
        old.package_dir = Some(other);
        record_in(&dir, &old, None).unwrap();
        assert_eq!(list_in(&dir)[0].adapter_version, "0.1.6");
    }

    #[test]
    fn matches_underscored_dcc_types_to_hyphenated_package_names() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("installs");
        let package = root
            .path()
            .join("adapters/meshy-dcc-substance3d-painter/1.2.3/package");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join(".meshy-dcc-package.sha256"), "a".repeat(64)).unwrap();
        let mut old = report("ok");
        old.dcc_type = "substance3d_painter".into();
        old.package_dir = Some(package);
        record_in(&dir, &old, None).unwrap();
        assert_eq!(list_in(&dir)[0].adapter_version, "1.2.3");
    }

    #[test]
    fn records_the_extracted_package_dir_when_there_is_one() {
        let dir = tempfile::tempdir().unwrap();
        let package = tempfile::tempdir().unwrap();
        let mut extracted = report("ok");
        extracted.package_dir = Some(package.path().to_path_buf());
        record_in(dir.path(), &extracted, None).unwrap();
        assert_eq!(
            list_in(dir.path())[0].package_dir.as_deref(),
            Some(fs::canonicalize(package.path()).unwrap().as_path())
        );

        // A host-installed connector has no package dir; neither has an old receipt.
        let other = tempfile::tempdir().unwrap();
        record_in(other.path(), &report("ok"), None).unwrap();
        assert_eq!(list_in(other.path())[0].package_dir, None);
        let old: InstallReceipt = serde_json::from_str(
            r#"{"dcc_type":"maya","adapter_version":"0.1.0","core_version":"0.2.2","installed_at":1}"#,
        )
        .unwrap();
        assert_eq!(old.package_dir, None);
    }
}
