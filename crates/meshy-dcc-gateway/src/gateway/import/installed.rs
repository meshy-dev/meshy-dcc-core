//! Installed DCC adapters and how each one can be started.
//!
//! Combines the catalog's declarations, install receipts and launch
//! plans. Returns no filesystem paths.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::catalog::ConnectorCatalog;
use super::types::InstalledDccInfo;

pub(crate) fn normalize_dcc(dcc: &str) -> String {
    dcc.trim().to_ascii_lowercase()
}

/// One key for every spelling of a DCC type (`substance3d-painter`,
/// `Substance3D_Painter`), as the catalog and launch plans match them.
#[must_use]
pub fn dcc_key(dcc_type: &str) -> String {
    meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(dcc_type)
}

/// Read install receipts + the catalog in effect + launch plans to summarize installed DCCs.
///
/// Strictly omits every absolute path (`project`, `package_dir`, `executable`).
pub(crate) fn discover_installed_dccs(registry_dir: &Path) -> Vec<InstalledDccInfo> {
    let receipts = meshy_dcc_lifecycle::application::install::receipt::list();
    let transition = meshy_dcc_paths::transition_registry_dir(registry_dir);
    classify_installed_dccs_from_receipts(
        ConnectorCatalog::current().entries(),
        &receipts,
        registry_dir,
        transition.as_deref(),
    )
}

/// Pure classifier combining catalog declarations, install receipts,
/// and launch plan files so global vs per-project auto-launch rules stay
/// deterministic and unit-testable. A host can be started for an import only
/// with the launch plan its install recorded, looked up in `registry_dir`,
/// then in the `transition` registry (read only).
pub(crate) fn classify_installed_dccs_from_receipts(
    catalog_entries: &[meshy_dcc_catalog::CatalogEntry],
    receipts: &[meshy_dcc_lifecycle::application::install::receipt::InstallReceipt],
    registry_dir: &Path,
    transition: Option<&Path>,
) -> Vec<InstalledDccInfo> {
    let mut catalog_by_dcc: BTreeMap<String, bool> = BTreeMap::new();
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
        for dcc in &entry.dcc {
            let key =
                meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(dcc);
            if !key.is_empty() {
                catalog_by_dcc.insert(key, per_project);
            }
        }
    }

    // A global receipt supersedes old project receipts even when timestamps tie.
    let global_receipts: BTreeSet<_> = receipts
        .iter()
        .filter(|receipt| receipt.project.is_none())
        .map(|receipt| dcc_key(&receipt.dcc_type))
        .collect();
    let mut installed: BTreeMap<String, InstalledDccInfo> = BTreeMap::new();

    for receipt in receipts {
        let dcc = normalize_dcc(&receipt.dcc_type);
        let lookup_key = dcc_key(&dcc);
        let has_global_receipt = global_receipts.contains(&lookup_key);
        let declared_per_project = catalog_by_dcc
            .get(&lookup_key)
            .copied()
            .unwrap_or(receipt.project.is_some());
        let can_auto_launch = (!declared_per_project || has_global_receipt)
            && meshy_dcc_lifecycle::application::instance_launch::can_start_host(
                registry_dir,
                transition,
                &dcc,
            );
        // The catalog may describe another release than the installed one: a
        // global install that can start is global whatever the catalog says.
        let per_project = declared_per_project && !can_auto_launch;
        let project_receipt_for_global = !per_project && receipt.project.is_some();
        if project_receipt_for_global && has_global_receipt {
            continue;
        }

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
                // After a switch to global installation, a project receipt alone
                // cannot establish that opening the host would connect it.
                installed: !project_receipt_for_global || can_auto_launch,
                installed_at: std::time::UNIX_EPOCH
                    .checked_add(std::time::Duration::from_secs(receipt.installed_at)),
                ..InstalledDccInfo::default()
            },
        );
    }

    installed.into_values().collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// Record a launch plan for `dcc` in `plans`, with `argv` after the
    /// executable.
    fn write_plan(plans: &Path, dcc: &str, argv: &[&str]) {
        std::fs::create_dir_all(plans).unwrap();
        let executable = plans.join("host-executable");
        std::fs::write(&executable, b"").unwrap();
        let argv: Vec<&str> = ["{executable}"].iter().chain(argv).copied().collect();
        let key = meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(dcc);
        std::fs::write(
            plans.join(format!("{key}.json")),
            serde_json::json!({"dcc_type": dcc, "executable": executable, "argv": argv})
                .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn discover_installed_dccs_classifies_global_hosts_as_auto_launchable_and_project_hosts_as_per_project()
     {
        use super::classify_installed_dccs_from_receipts;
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
        // catalog metadata keeps it global; its install recorded a launch plan.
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

        let plans = dir
            .path()
            .join(meshy_dcc_lifecycle::domain::start_instance::LAUNCH_PLAN_DIR_NAME);
        std::fs::create_dir_all(&plans).unwrap();
        for dcc in [
            "blender",
            "substance3d_painter",
            "maya",
            "3dsmax",
            "houdini",
            "unity",
        ] {
            write_plan(&plans, dcc, &[]);
        }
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
        }
    }

    #[test]
    fn global_install_requires_a_global_receipt_or_a_usable_plan_after_migration() {
        use meshy_dcc_lifecycle::application::install::receipt::InstallReceipt;

        let dir = tempfile::tempdir().unwrap();
        let classify = |receipts: &[InstallReceipt]| {
            super::classify_installed_dccs_from_receipts(
                super::ConnectorCatalog::bundled().entries(),
                receipts,
                dir.path(),
                None,
            )
        };
        let project = InstallReceipt {
            dcc_type: "blender".into(),
            adapter_version: "1.0.0".into(),
            core_version: "0.4.0".into(),
            installed_at: 1,
            project: Some(dir.path().join("project")),
            package_dir: None,
        };
        let global = InstallReceipt {
            project: None,
            adapter_version: "2.0.0".into(),
            ..project.clone()
        };

        assert!(classify(&[]).is_empty());
        let legacy = classify(std::slice::from_ref(&project));
        assert!(!legacy[0].installed);
        assert!(!legacy[0].per_project);
        assert!(!legacy[0].can_auto_launch);
        for receipts in [
            vec![global.clone()],
            vec![project.clone(), global.clone()],
            vec![global.clone(), project.clone()],
        ] {
            let hosts = classify(&receipts);
            assert_eq!(hosts.len(), 1);
            assert!(hosts[0].installed);
            assert!(!hosts[0].can_auto_launch);
            assert_eq!(hosts[0].adapter_version.as_deref(), Some("2.0.0"));
        }

        let plans = dir
            .path()
            .join(meshy_dcc_lifecycle::domain::start_instance::LAUNCH_PLAN_DIR_NAME);
        write_plan(&plans, "blender", &[]);
        for receipts in [vec![project.clone()], vec![project, global]] {
            let hosts = classify(&receipts);
            assert!(hosts[0].installed && hosts[0].can_auto_launch);
        }
    }

    /// The catalog may still describe a connector's earlier, per-project
    /// release: a global install that recorded a usable launch plan decides.
    #[test]
    fn a_launchable_global_install_outranks_a_per_project_catalog() {
        use meshy_dcc_lifecycle::application::install::receipt::InstallReceipt;

        let dir = tempfile::tempdir().unwrap();
        let classify = |receipts: &[InstallReceipt]| {
            let mut hosts = super::classify_installed_dccs_from_receipts(
                super::ConnectorCatalog::bundled().entries(),
                receipts,
                dir.path(),
                None,
            );
            assert_eq!(hosts.len(), 1);
            hosts.remove(0)
        };
        let global = InstallReceipt {
            dcc_type: "unity".into(),
            adapter_version: "2.0.0".into(),
            core_version: "0.4.0".into(),
            installed_at: 1,
            project: None,
            package_dir: None,
        };
        let project = InstallReceipt {
            adapter_version: "1.0.0".into(),
            installed_at: 2,
            project: Some(dir.path().join("project")),
            ..global.clone()
        };
        let mixed = [global.clone(), project.clone()];

        // Without a launch plan the catalog's word stands.
        assert!(classify(std::slice::from_ref(&global)).per_project);
        assert!(classify(&mixed).per_project);

        let plans = dir
            .path()
            .join(meshy_dcc_lifecycle::domain::start_instance::LAUNCH_PLAN_DIR_NAME);
        write_plan(&plans, "unity", &["{project}"]);
        assert!(classify(&mixed).per_project, "the plan opens a project");

        write_plan(&plans, "unity", &[]);
        for receipts in [std::slice::from_ref(&global), &mixed] {
            let host = classify(receipts);
            assert!(!host.per_project && host.can_auto_launch && host.installed);
            assert_eq!(host.adapter_version.as_deref(), Some("2.0.0"));
        }
        // A plan alone does not make a project install global.
        let host = classify(std::slice::from_ref(&project));
        assert!(host.per_project && !host.can_auto_launch && host.installed);
    }

    /// Without the launch plan its install records, a host is not started
    /// for an import: core does not build a launch from the catalog.
    #[test]
    fn a_global_host_without_a_recorded_launch_plan_cannot_be_started() {
        use super::classify_installed_dccs_from_receipts;
        use meshy_dcc_lifecycle::application::install::receipt::InstallReceipt;

        let entries =
            meshy_dcc_catalog::load_from_str(include_str!("../../../../../meshy-dcc-catalog.yml"))
                .expect("load bundled catalog");
        let receipts = vec![InstallReceipt {
            dcc_type: "blender".to_string(),
            adapter_version: "0.1.4".to_string(),
            core_version: "0.3.0".to_string(),
            installed_at: 1_700_000_000,
            project: None,
            package_dir: None,
        }];
        let dir = tempfile::tempdir().unwrap();
        let classified =
            classify_installed_dccs_from_receipts(&entries, &receipts, dir.path(), None);
        assert_eq!(classified.len(), 1);
        assert!(!classified[0].per_project);
        assert!(!classified[0].can_auto_launch);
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
        write_plan(&plans, "custom-host", &[]);
        assert!(!launchable(None));
        assert!(launchable(Some(&legacy)));
        assert!(!registry.exists());

        // A plan that opens a project, or one that does not parse, is not
        // the plan of a host started for an import.
        write_plan(&plans, "custom-host", &["{project}"]);
        assert!(!launchable(Some(&legacy)));
        std::fs::write(plans.join("custom_host.json"), "{}").unwrap();
        assert!(!launchable(Some(&legacy)));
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
