//! Read-only evidence for the connector list. Leave the installation history
//! intact, including receipts for projects on temporarily disconnected drives.

use std::fs;
use std::path::{Path, PathBuf};

use super::receipt::InstallReceipt;

pub(super) fn present_receipts(mut receipts: Vec<InstallReceipt>) -> Vec<InstallReceipt> {
    receipts.retain(|receipt| {
        receipt.project.as_ref().is_none_or(|p| p.exists())
            && receipt
                .package_dir
                .as_ref()
                .is_none_or(|p| p.join(".meshy-dcc-package.sha256").is_file())
    });
    receipts
}

/// A missing key means no probe is available. Null means the extension is absent.
pub(super) fn disk_versions() -> serde_json::Value {
    let blender = extensions_root().as_deref().and_then(extension_version);
    serde_json::json!({ "blender": blender })
}

// Blender installs its zip directly, so there is no extracted package path
// on the receipt. Inspect the user repository targeted by the installer.
fn extensions_root() -> Option<PathBuf> {
    if let Some(root) = super::non_empty_env_path("BLENDER_USER_EXTENSIONS") {
        return Some(root);
    }
    if let Some(root) = super::non_empty_env_path("BLENDER_USER_RESOURCES") {
        return Some(root.join("extensions"));
    }
    let base = dirs::config_dir()?.join(if cfg!(windows) {
        "Blender Foundation/Blender"
    } else if cfg!(target_os = "macos") {
        "Blender"
    } else {
        "blender"
    });
    // A previous profile can still contain a copy after the active one
    // has been removed. Look in the newest profile, not the newest install.
    latest_profile(&base).map(|profile| profile.join("extensions"))
}

fn latest_profile(base: &Path) -> Option<PathBuf> {
    let profile = fs::read_dir(base)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let (major, minor) = name.to_str()?.split_once('.')?;
            let key = (major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?);
            entry
                .file_type()
                .ok()?
                .is_dir()
                .then(|| (key, entry.path()))
        })
        .max()?;
    Some(profile.1)
}

fn extension_version(root: &Path) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Manifest {
        id: String,
        version: String,
    }

    let package = root.join("user_default/meshy_dcc_blender");
    let path = package.join("blender_manifest.toml");
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 64 * 1024 || !package.join("__init__.py").is_file() {
        return None;
    }
    let manifest: Manifest = toml::from_str(&fs::read_to_string(path).ok()?).ok()?;
    (manifest.id == "meshy_dcc_blender" && !manifest.version.is_empty()).then_some(manifest.version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_inventory_reads_the_installed_version_and_detects_removal() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("user_default/meshy_dcc_blender");
        std::fs::create_dir_all(&package).unwrap();
        let manifest = package.join("blender_manifest.toml");
        std::fs::write(&manifest, "id = 'meshy_dcc_blender'\nversion = '0.1.4'").unwrap();
        std::fs::write(package.join("__init__.py"), "").unwrap();
        assert_eq!(extension_version(root.path()).as_deref(), Some("0.1.4"));
        std::fs::remove_file(manifest).unwrap();
        assert!(extension_version(root.path()).is_none());
    }

    #[test]
    fn newest_profile_is_selected_numerically_even_if_the_extension_is_missing() {
        let base = tempfile::tempdir().unwrap();
        for name in ["4.9", "4.10", "other"] {
            fs::create_dir(base.path().join(name)).unwrap();
        }
        assert_eq!(latest_profile(base.path()), Some(base.path().join("4.10")));
    }

    #[test]
    fn missing_packages_and_projects_are_not_counted() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join(".meshy-dcc-package.sha256");
        let mut receipt = InstallReceipt {
            dcc_type: "example".into(),
            adapter_version: "1.0.0".into(),
            core_version: "1.0.0".into(),
            installed_at: 1,
            package_dir: Some(root.path().to_owned()),
            project: None,
        };
        assert!(present_receipts(vec![receipt.clone()]).is_empty());
        fs::write(marker, "checksum").unwrap();
        assert_eq!(present_receipts(vec![receipt.clone()]).len(), 1);
        receipt.project = Some(root.path().join("removed"));
        assert!(present_receipts(vec![receipt]).is_empty());
    }
}
