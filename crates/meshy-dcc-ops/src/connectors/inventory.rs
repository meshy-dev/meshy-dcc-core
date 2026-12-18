//! Read-only evidence for the connector list. Leave the installation history
//! intact, including receipts for projects on temporarily disconnected drives.

use std::fs;
use std::path::Path;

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

/// Explicit overrides share one extension directory. Otherwise Blender
/// separates its user repositories by host version. Return no local paths.
pub(super) fn disk_versions() -> serde_json::Value {
    let root = super::non_empty_env_path("BLENDER_USER_EXTENSIONS").or_else(|| {
        super::non_empty_env_path("BLENDER_USER_RESOURCES").map(|p| p.join("extensions"))
    });
    if let Some(root) = root {
        return serde_json::json!({ "blender": extension_version(&root) });
    }
    let Some(config) = dirs::config_dir() else {
        return serde_json::json!({});
    };
    let base = config.join(if cfg!(windows) {
        "Blender Foundation/Blender"
    } else if cfg!(target_os = "macos") {
        "Blender"
    } else {
        "blender"
    });
    serde_json::json!({ "blender": profile_versions(&base) })
}

fn profile_versions(base: &Path) -> serde_json::Value {
    let mut profiles = serde_json::Map::new();
    let Ok(entries) = fs::read_dir(base) else {
        return serde_json::Value::Object(profiles);
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((major, minor)) = name.to_str().and_then(|s| s.split_once('.')) else {
            continue;
        };
        let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>()) else {
            continue;
        };
        let key = format!("{major}.{minor}");
        if name != key.as_str() || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let version = extension_version(&entry.path().join("extensions"));
        profiles.insert(key, serde_json::json!(version));
    }
    serde_json::Value::Object(profiles)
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
    fn profiles_keep_separate_versions_and_removals() {
        let base = tempfile::tempdir().unwrap();
        for name in ["4.9", "4.10", "other"] {
            fs::create_dir(base.path().join(name)).unwrap();
        }
        let package = base
            .path()
            .join("4.9/extensions/user_default/meshy_dcc_blender");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("__init__.py"), "").unwrap();
        fs::write(
            package.join("blender_manifest.toml"),
            "id = 'meshy_dcc_blender'\nversion = '0.1.4'",
        )
        .unwrap();
        assert_eq!(
            profile_versions(base.path()),
            serde_json::json!({"4.9":"0.1.4","4.10":null})
        );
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
