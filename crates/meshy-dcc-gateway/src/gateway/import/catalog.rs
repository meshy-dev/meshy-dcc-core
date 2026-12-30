//! What the connector catalog says about each DCC: whether its connector
//! installs per project, and whether it is published for this system. The
//! commands the import routes show users come from here.

use std::collections::BTreeMap;

pub(crate) use meshy_dcc_lifecycle::application::scene_import::CatalogHost;
#[cfg(test)]
pub(crate) use meshy_dcc_lifecycle::application::scene_import::{BUNDLED_CATALOG, catalog_hosts};
pub use meshy_dcc_lifecycle::application::scene_import::{
    ConnectorCatalog, connector_install_command, install_command,
};

use super::types::InstallCommand;

/// Every connector published for this system, with its install command.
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
        for commands in [&mac, &windows] {
            for dcc in ["roblox", "zbrush"] {
                let connector = find(commands, dcc).unwrap();
                assert!(!connector.per_project, "{dcc}");
                assert_eq!(
                    connector.install_command,
                    format!("meshy-dcc install --dcc-type {dcc} --execute")
                );
            }
        }
        let linux = commands_of(&hosts("linux-x86_64"));
        assert_eq!(
            linux
                .iter()
                .map(|connector| connector.dcc_type.as_str())
                .collect::<Vec<_>>(),
            [
                "blender", "freecad", "godot", "openscad", "openusd", "unity"
            ]
        );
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
