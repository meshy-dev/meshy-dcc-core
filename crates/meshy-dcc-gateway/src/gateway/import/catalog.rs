//! What the bundled connector catalog says about each DCC: whether its
//! connector installs per project, and whether it is published for this
//! system. The commands the import routes show users come from here.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use meshy_dcc_catalog::CatalogEntry;
use meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key;

use super::installed::normalize_dcc;
use super::types::InstallCommand;

pub(crate) const BUNDLED_CATALOG: &str = include_str!("../../../../../meshy-dcc-catalog.yml");

/// Catalog facts about one DCC's connector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CatalogHost {
    /// The connector installs into a project (`project_steps`).
    pub per_project: bool,
    /// A build is published for this system.
    pub available_here: bool,
}

/// The bundled catalog's entries, parsed once.
pub(crate) fn bundled_entries() -> &'static [CatalogEntry] {
    static ENTRIES: OnceLock<Vec<CatalogEntry>> = OnceLock::new();
    ENTRIES.get_or_init(|| meshy_dcc_catalog::load_from_str(BUNDLED_CATALOG).unwrap_or_default())
}

/// The bundled catalog's connector entries, keyed by DCC type as entries
/// spell it, trimmed and in lower case.
pub(crate) fn bundled_hosts() -> &'static BTreeMap<String, CatalogHost> {
    static HOSTS: OnceLock<BTreeMap<String, CatalogHost>> = OnceLock::new();
    HOSTS.get_or_init(|| catalog_hosts(bundled_entries(), current_platform_key()))
}

/// Connector facts of `entries` on `platform` (`macos-arm64`, ...).
pub(crate) fn catalog_hosts(
    entries: &[CatalogEntry],
    platform: &str,
) -> BTreeMap<String, CatalogHost> {
    let mut hosts = BTreeMap::new();
    for entry in entries {
        if !entry.tags.iter().any(|t| t.eq_ignore_ascii_case("adapter")) {
            continue;
        }
        let Some(install) = entry.install.as_ref() else {
            continue;
        };
        let per_project = install
            .host
            .iter()
            .chain(install.platforms.values().filter_map(|p| p.host.as_ref()))
            .any(|host| !host.project_steps.is_empty());
        let published = entry
            .policy
            .as_ref()
            .is_none_or(|policy| policy.installation != "not_available");
        let built_here = install.platforms.is_empty() || install.platforms.contains_key(platform);
        for dcc in &entry.dcc {
            let dcc = normalize_dcc(dcc);
            if dcc.is_empty() {
                continue;
            }
            hosts.insert(
                dcc,
                CatalogHost {
                    per_project,
                    available_here: published && built_here,
                },
            );
        }
    }
    hosts
}

/// The bundled catalog's entry for `dcc_type`, however it is spelled.
pub(crate) fn catalog_host(dcc_type: &str) -> Option<CatalogHost> {
    let key = normalized_dcc_key(dcc_type);
    bundled_hosts()
        .iter()
        .find(|(dcc, _)| normalized_dcc_key(dcc) == key)
        .map(|(_, host)| *host)
}

/// The command a user runs to install or upgrade the `dcc_type` connector.
/// A per-project connector's command carries the literal `<project-folder>`.
#[must_use]
pub fn install_command(dcc_type: &str, per_project: bool) -> String {
    if per_project {
        format!("meshy-dcc install --dcc-type {dcc_type} --project <project-folder> --execute")
    } else {
        format!("meshy-dcc install --dcc-type {dcc_type} --execute")
    }
}

/// The command that installs or upgrades the `dcc_type` connector, with
/// `--project <project-folder>` when the bundled catalog lists it as a
/// per-project connector.
#[must_use]
pub fn connector_install_command(dcc_type: &str) -> String {
    install_command(
        dcc_type,
        catalog_host(dcc_type).is_some_and(|host| host.per_project),
    )
}

/// Every connector published for this system, with its install command.
pub(crate) fn install_commands() -> Vec<InstallCommand> {
    commands_of(bundled_hosts())
}

pub(crate) fn commands_of(hosts: &BTreeMap<String, CatalogHost>) -> Vec<InstallCommand> {
    hosts
        .iter()
        .filter(|(_, host)| host.available_here)
        .map(|(dcc, host)| InstallCommand {
            dcc_type: dcc.clone(),
            per_project: host.per_project,
            install_command: install_command(dcc, host.per_project),
        })
        .collect()
}

/// The catalog's key for the running system.
pub(crate) fn current_platform_key() -> &'static str {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(platform: &str) -> BTreeMap<String, CatalogHost> {
        let entries = meshy_dcc_catalog::load_from_str(BUNDLED_CATALOG).unwrap();
        catalog_hosts(&entries, platform)
    }

    #[test]
    fn install_commands_list_connectors_published_for_the_system() {
        let mac = commands_of(&hosts("macos-arm64"));
        let find = |commands: &[InstallCommand], dcc: &str| {
            commands.iter().find(|c| c.dcc_type == dcc).cloned()
        };
        assert_eq!(
            find(&mac, "blender").unwrap().install_command,
            "meshy-dcc install --dcc-type blender --execute"
        );
        let unity = find(&mac, "unity").unwrap();
        assert!(unity.per_project);
        assert_eq!(
            unity.install_command,
            "meshy-dcc install --dcc-type unity --project <project-folder> --execute"
        );
        // Not published, or no build for this system.
        assert!(find(&mac, "omniverse").is_none());
        assert!(find(&mac, "3dsmax").is_none());
        let windows = commands_of(&hosts("windows-x86_64"));
        assert!(find(&windows, "3dsmax").is_some());
        assert!(commands_of(&hosts("linux-x86_64")).is_empty());
    }

    #[test]
    fn catalog_dcc_types_are_trimmed_and_in_lower_case() {
        let mut entry = meshy_dcc_catalog::load_from_str(BUNDLED_CATALOG)
            .unwrap()
            .into_iter()
            .find(|entry| entry.dcc.iter().any(|dcc| dcc == "blender"))
            .unwrap();
        entry.dcc = vec![" Blender ".to_string()];
        let hosts = catalog_hosts(&[entry], "macos-arm64");
        assert_eq!(hosts.keys().collect::<Vec<_>>(), ["blender"]);
        let commands = commands_of(&hosts);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].dcc_type, "blender");
        assert_eq!(
            commands[0].install_command,
            "meshy-dcc install --dcc-type blender --execute"
        );
    }
}
