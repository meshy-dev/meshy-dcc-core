//! Installed DCC adapters and how each one can be started.
//!
//! Combines the bundled catalog's declarations, install receipts and launch
//! plans. Returns no filesystem paths.

use std::collections::BTreeMap;
use std::path::Path;

use super::types::InstalledDccInfo;

const BUNDLED_CATALOG: &str = include_str!("../../../../../meshy-dcc-catalog.yml");

pub(crate) fn normalize_dcc(dcc: &str) -> String {
    dcc.trim().to_ascii_lowercase()
}

/// Read install receipts + bundled catalog + launch plans to summarize installed DCCs.
///
/// Strictly omits every absolute path (`project`, `package_dir`, `executable`).
pub(crate) fn discover_installed_dccs(registry_dir: &Path) -> Vec<InstalledDccInfo> {
    let catalog_entries = meshy_dcc_catalog::load_from_str(BUNDLED_CATALOG).unwrap_or_default();
    let receipts = meshy_dcc_lifecycle::application::install::receipt::list();
    let transition = meshy_dcc_paths::transition_registry_dir(registry_dir);
    classify_installed_dccs_from_receipts(
        &catalog_entries,
        &receipts,
        registry_dir,
        transition.as_deref(),
    )
}

/// Pure classifier combining bundled catalog declarations, install receipts,
/// and launch plan files so global vs per-project auto-launch rules stay
/// deterministic and unit-testable. Launch plans are looked up in
/// `registry_dir`, then in the `transition` registry (read only).
pub(crate) fn classify_installed_dccs_from_receipts(
    catalog_entries: &[meshy_dcc_catalog::CatalogEntry],
    receipts: &[meshy_dcc_lifecycle::application::install::receipt::InstallReceipt],
    registry_dir: &Path,
    transition: Option<&Path>,
) -> Vec<InstalledDccInfo> {
    let mut catalog_by_dcc: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    for entry in catalog_entries {
        // Placeholders without an install block carry no host facts; skipping them
        // lets receipts decide for hosts installed from a newer signed catalog.
        if !entry.tags.iter().any(|t| t.eq_ignore_ascii_case("adapter")) || entry.install.is_none()
        {
            continue;
        }
        let per_project = entry.install.as_ref().is_some_and(|install| {
            install
                .host
                .iter()
                .chain(install.platforms.values().filter_map(|p| p.host.as_ref()))
                .any(|host| !host.project_steps.is_empty())
        });
        let has_launch_template = entry.install.as_ref().is_some_and(|install| {
            install
                .host
                .iter()
                .chain(install.platforms.values().filter_map(|p| p.host.as_ref()))
                .any(|host| host.launch.is_some())
        });
        for dcc in &entry.dcc {
            let key =
                meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(dcc);
            if !key.is_empty() {
                catalog_by_dcc.insert(key, (per_project, has_launch_template));
            }
        }
    }

    let mut installed: BTreeMap<String, InstalledDccInfo> = BTreeMap::new();

    for receipt in receipts {
        let dcc = normalize_dcc(&receipt.dcc_type);
        let lookup_key =
            meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(&dcc);
        let launch_plan_exists =
            meshy_dcc_lifecycle::application::instance_launch::plan::state_plan(
                registry_dir,
                transition,
                &dcc,
            )
            .is_some();

        // Catalog declarations are authoritative for built-in hosts: an incidental
        // `project` path on an older receipt must not turn a global host (e.g.
        // Blender, Painter, Maya, 3ds Max, Houdini) into a non-launchable per-project host.
        let (per_project, can_auto_launch) = match catalog_by_dcc.get(&lookup_key).copied() {
            Some((catalog_per_project, catalog_launchable)) => (
                catalog_per_project,
                !catalog_per_project && (launch_plan_exists || catalog_launchable),
            ),
            None => {
                let is_per_project = receipt.project.is_some();
                (is_per_project, !is_per_project && launch_plan_exists)
            }
        };

        installed.insert(
            dcc.clone(),
            InstalledDccInfo {
                display_name: meshy_dcc_models::DccName::parse(&dcc)
                    .display_name()
                    .to_string(),
                dcc_type: dcc,
                adapter_version: Some(receipt.adapter_version.clone()),
                per_project,
                can_auto_launch,
                installed: true,
            },
        );
    }

    installed.into_values().collect()
}

/// Resolve the launch argv template declared in the bundled catalog for a global host.
pub(crate) fn catalog_launch_template(dcc_type: &str) -> Option<Vec<String>> {
    let target_key =
        meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(dcc_type);
    let entries = meshy_dcc_catalog::load_from_str(BUNDLED_CATALOG).ok()?;
    for entry in entries {
        if !entry.tags.iter().any(|t| t.eq_ignore_ascii_case("adapter")) {
            continue;
        }
        let matches_dcc = entry.dcc.iter().any(|d| {
            meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(d)
                == target_key
        });
        if !matches_dcc {
            continue;
        }
        let install = entry.install.as_ref()?;
        let per_project = install
            .host
            .iter()
            .chain(install.platforms.values().filter_map(|p| p.host.as_ref()))
            .any(|h| !h.project_steps.is_empty());
        if per_project {
            return None;
        }
        let platform_key = current_catalog_platform_key();
        if let Some(platform) = install.platforms.get(platform_key)
            && let Some(launch) = platform.host.as_ref().and_then(|h| h.launch.clone())
        {
            return Some(launch);
        }
        if let Some(launch) = install.host.as_ref().and_then(|h| h.launch.clone()) {
            return Some(launch);
        }
    }
    None
}

fn current_catalog_platform_key() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-arm64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        "linux-x86_64"
    }
}

/// Path to a global host's launch plan in the gateway registry directory.
pub(crate) fn launch_plan_file(registry_dir: &Path, dcc_type: &str) -> std::path::PathBuf {
    let key = meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(dcc_type);
    registry_dir
        .join(meshy_dcc_lifecycle::domain::start_instance::LAUNCH_PLAN_DIR_NAME)
        .join(format!("{key}.json"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn discover_installed_dccs_classifies_global_hosts_as_auto_launchable_and_project_hosts_as_per_project()
     {
        use super::{catalog_launch_template, classify_installed_dccs_from_receipts};
        use meshy_dcc_lifecycle::application::install::receipt::InstallReceipt;
        use std::path::PathBuf;

        const CATALOG_YAML: &str = include_str!("../../../../../meshy-dcc-catalog.yml");
        let entries = meshy_dcc_catalog::load_from_str(CATALOG_YAML).expect("load bundled catalog");
        let dir = tempfile::tempdir().unwrap();

        let make_receipt = |dcc: &str, project: Option<PathBuf>| InstallReceipt {
            dcc_type: dcc.to_string(),
            adapter_version: "0.1.3".to_string(),
            core_version: "0.2.4".to_string(),
            installed_at: 1_700_000_000,
            project,
            package_dir: None,
        };

        // Even if a global host receipt happens to record an incidental project path,
        // catalog metadata keeps it global and auto-launchable.
        let receipts = vec![
            make_receipt("blender", Some(PathBuf::from("/tmp/incidental-project"))),
            make_receipt("substance3d_painter", None),
            make_receipt("maya", None),
            make_receipt("3dsmax", None),
            make_receipt("houdini", None),
            make_receipt("unity", Some(PathBuf::from("/tmp/unity-proj"))),
            make_receipt("unreal", Some(PathBuf::from("/tmp/unreal-proj"))),
            make_receipt("godot", Some(PathBuf::from("/tmp/godot-proj"))),
            make_receipt("freecad", Some(PathBuf::from("/tmp/freecad-proj"))),
            make_receipt("openscad", Some(PathBuf::from("/tmp/openscad-proj"))),
            make_receipt("material-maker", Some(PathBuf::from("/tmp/mm-proj"))),
        ];

        let classified =
            classify_installed_dccs_from_receipts(&entries, &receipts, dir.path(), None);
        let find = |dcc: &str| {
            classified
                .iter()
                .find(|item| item.dcc_type == dcc)
                .unwrap_or_else(|| panic!("missing classified entry for {dcc}"))
        };

        for global in [
            "blender",
            "substance3d_painter",
            "maya",
            "3dsmax",
            "houdini",
        ] {
            let info = find(global);
            assert!(!info.per_project, "expected {global} per_project == false");
            assert!(
                info.can_auto_launch,
                "expected {global} can_auto_launch == true"
            );
            assert!(
                catalog_launch_template(global).is_some(),
                "expected catalog launch template for {global}"
            );
        }

        for per_proj in [
            "unity",
            "unreal",
            "godot",
            "freecad",
            "openscad",
            "material-maker",
        ] {
            let info = find(per_proj);
            assert!(info.per_project, "expected {per_proj} per_project == true");
            assert!(
                !info.can_auto_launch,
                "expected {per_proj} can_auto_launch == false"
            );
            assert!(
                catalog_launch_template(per_proj).is_none(),
                "expected no global launch template for {per_proj}"
            );
        }
    }

    /// A launch plan an older install recorded only in the transition registry
    /// still makes its host auto-launchable; that registry is only read.
    #[test]
    fn discover_installed_dccs_reads_launch_plans_of_the_transition_registry() {
        use super::classify_installed_dccs_from_receipts;
        use meshy_dcc_lifecycle::application::install::receipt::InstallReceipt;

        let entries =
            meshy_dcc_catalog::load_from_str(include_str!("../../../../../meshy-dcc-catalog.yml"))
                .expect("load bundled catalog");
        let receipts = vec![InstallReceipt {
            dcc_type: "custom-host".to_string(),
            adapter_version: "0.1.3".to_string(),
            core_version: "0.2.4".to_string(),
            installed_at: 1_700_000_000,
            project: None,
            package_dir: None,
        }];
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("registry");
        let legacy = dir.path().join("legacy");
        let launchable = |transition: Option<&std::path::Path>| {
            let classified =
                classify_installed_dccs_from_receipts(&entries, &receipts, &registry, transition);
            assert_eq!(classified.len(), 1);
            classified[0].can_auto_launch
        };

        assert!(!launchable(Some(&legacy)));
        let plans = legacy.join(meshy_dcc_lifecycle::domain::start_instance::LAUNCH_PLAN_DIR_NAME);
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(plans.join("custom_host.json"), "{}").unwrap();
        assert!(!launchable(None));
        assert!(launchable(Some(&legacy)));
        assert!(!registry.exists());
    }

    #[test]
    fn classify_ignores_not_yet_available_catalog_placeholders() {
        use super::classify_installed_dccs_from_receipts;
        use meshy_dcc_lifecycle::application::install::receipt::InstallReceipt;
        use std::path::PathBuf;

        const CATALOG_YAML: &str = include_str!("../../../../../meshy-dcc-catalog.yml");
        let entries = meshy_dcc_catalog::load_from_str(CATALOG_YAML).expect("load bundled catalog");
        let dir = tempfile::tempdir().unwrap();

        // A connector that is still a placeholder in the bundled catalog (no install
        // block) can be installed from a newer signed catalog; its receipt must decide
        // whether it is per-project instead of the placeholder's empty defaults.
        let receipt = InstallReceipt {
            dcc_type: "openusd".to_string(),
            adapter_version: "0.1.0".to_string(),
            core_version: "0.3.0".to_string(),
            installed_at: 1_700_000_000,
            project: Some(PathBuf::from("/tmp/openusd-proj")),
            package_dir: None,
        };
        let classified =
            classify_installed_dccs_from_receipts(&entries, &[receipt], dir.path(), None);
        let info = classified
            .iter()
            .find(|item| item.dcc_type == "openusd")
            .expect("openusd classified");
        assert!(
            info.per_project,
            "openusd receipt with a project is per-project"
        );
        assert!(!info.can_auto_launch);
    }
}
