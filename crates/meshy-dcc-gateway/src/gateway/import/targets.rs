//! Import targets: every live instance, and whether and how it imports.
//!
//! An instance imports through the `capabilities.scene_import` declaration
//! its connector writes to the registry. Nothing else counts: no other key,
//! no capability index lookup, no default formats. No per-host branches.

use std::path::Path;
use std::time::SystemTime;

use meshy_dcc_cloud::import_params::{SceneImportRefusal, parse_scene_import, scene_import_value};
use meshy_dcc_gateway_core::capability_naming::instance_short;
use meshy_dcc_lifecycle::application::scene_import::{MissingDeclaration, missing_declaration};
use meshy_dcc_transport::discovery::types::ServiceEntry;

use crate::gateway::http_registration::entry_registry_source;

use super::catalog::install_command;
use super::host::ImportHost;
use super::installed::{dcc_key, normalize_dcc};
use super::scrub::scrub_message;
use super::types::{ImportContract, ImportTarget, SceneImportDeclaration, UnsupportedReason};

/// What an instance's registry row declares about scene import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Declaration {
    Supported(SceneImportDeclaration),
    Unsupported(UnsupportedReason),
    /// No `scene_import` key.
    Missing(MissingDeclaration),
}

/// Read the connector's `capabilities.scene_import` declaration from `entry`.
pub(crate) fn read_declaration(entry: &ServiceEntry, now: SystemTime) -> Declaration {
    let value = scene_import_value(entry.extras.get("capabilities"));
    match parse_scene_import(value) {
        Ok(declared) => Declaration::Supported(SceneImportDeclaration {
            contract: ImportContract {
                formats: declared.formats,
                accepts_animation: declared.accepts_animation,
                accepts_multiple_animations: declared.accepts_multiple_animations,
                max_file_size_mb: declared.max_file_size_mb,
                supports_project_open_options: declared.supports_project_open_options,
            },
            skill: declared.skill,
            tool: declared.tool,
        }),
        Err(SceneImportRefusal::Missing) => Declaration::Missing(missing_declaration(
            &entry.dcc_type,
            entry.adapter_version.as_deref(),
            Some(entry_registry_source(entry)),
            Some(entry.registered_at),
            now,
        )),
        Err(SceneImportRefusal::NotSupported) => {
            Declaration::Unsupported(UnsupportedReason::ImportNotSupported)
        }
        Err(SceneImportRefusal::Invalid) => {
            Declaration::Unsupported(UnsupportedReason::AdapterCapabilityInvalid)
        }
        Err(SceneImportRefusal::NewerVersion) => {
            Declaration::Unsupported(UnsupportedReason::CoreUpgradeRequired)
        }
    }
}

/// Whether the `dcc_type` connector installs per project: how it is
/// installed, else the catalog's word. A connector the catalog installs
/// globally is never per-project.
pub(crate) fn per_project(host: &dyn ImportHost, dcc_type: &str) -> bool {
    let catalog = host.catalog().host(dcc_type).map(|host| host.per_project);
    catalog != Some(false)
        && host
            .installed_hosts()
            .iter()
            .find(|info| dcc_key(&info.dcc_type) == dcc_key(dcc_type))
            .map_or(catalog == Some(true), |info| info.per_project)
}

/// Every live instance as an import target, sorted by DCC type and instance ID.
pub(crate) async fn discover_targets(host: &dyn ImportHost) -> Vec<ImportTarget> {
    let live = host.live_instances().await;
    let now = SystemTime::now();
    let mut targets: Vec<ImportTarget> = live
        .iter()
        .map(|entry| build_target(host, entry, now))
        .collect();
    targets.sort_by(|a, b| {
        a.dcc_type
            .cmp(&b.dcc_type)
            .then(a.instance_id.cmp(&b.instance_id))
    });
    targets
}

/// One live instance as an import target.
pub(crate) fn build_target(
    host: &dyn ImportHost,
    entry: &ServiceEntry,
    now: SystemTime,
) -> ImportTarget {
    let dcc_type = normalize_dcc(&entry.dcc_type);
    let mut target = ImportTarget {
        instance_id: entry.instance_id.to_string(),
        instance_short: instance_short(&entry.instance_id),
        display_name: sanitized_display_name(entry),
        host_version: entry.version.clone(),
        adapter_version: entry.adapter_version.clone(),
        status: host.instance_status(entry),
        import_supported: false,
        unsupported_reason: None,
        upgrade_command: None,
        import_contract: None,
        declaration: None,
        awaiting_declaration: false,
        reason: None,
        dcc_type,
    };
    match read_declaration(entry, now) {
        Declaration::Supported(declaration) => {
            target.import_supported = true;
            target.import_contract = Some(declaration.contract.clone());
            target.declaration = Some(declaration);
        }
        Declaration::Missing(MissingDeclaration::Wait | MissingDeclaration::Retry) => {
            // Keep the instance selectable while it finishes starting.
            target.awaiting_declaration = true;
            target.status = "booting".to_string();
        }
        Declaration::Missing(MissingDeclaration::Upgrade) => {
            set_reason(host, &mut target, UnsupportedReason::AdapterUpgradeRequired)
        }
        Declaration::Unsupported(reason) => set_reason(host, &mut target, reason),
    }
    target
}

fn set_reason(host: &dyn ImportHost, target: &mut ImportTarget, reason: UnsupportedReason) {
    target.reason = Some(reason);
    target.unsupported_reason = Some(reason.as_str().to_string());
    target.upgrade_command = reason
        .needs_connector_upgrade()
        .then(|| install_command(&target.dcc_type, per_project(host, &target.dcc_type)));
}

/// Produce a human-friendly display name for an instance without leaking absolute paths.
fn sanitized_display_name(entry: &ServiceEntry) -> String {
    if let Some(ref name) = entry.display_name {
        let trimmed = name.trim();
        if !trimmed.is_empty() && !looks_like_absolute_path(trimmed) {
            // A path inside the name (`Blender (/Users/a/city.blend)`) goes.
            return scrub_message(trimmed);
        }
    }
    let dcc_label = meshy_dcc_models::DccName::parse(&entry.dcc_type)
        .display_name()
        .to_string();
    if let Some(ref scene) = entry.scene
        && let Some(base) = Path::new(scene).file_name().and_then(|s| s.to_str())
        && !base.is_empty()
    {
        return format!("{dcc_label} ({base})");
    }
    dcc_label
}

fn looks_like_absolute_path(s: &str) -> bool {
    s.starts_with('/')
        || s.starts_with("\\\\")
        || (s.len() >= 3
            && s.as_bytes()[1] == b':'
            && (s.as_bytes()[2] == b'\\' || s.as_bytes()[2] == b'/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_versions_do_not_imply_a_pending_declaration() {
        use crate::gateway::http_registration::{
            REGISTRY_SOURCE_METADATA_KEY, SOURCE_HTTP, SOURCE_MDNS, SOURCE_RELAY,
        };
        let mut entry = ServiceEntry::new("blender", "127.0.0.1", 9).with_adapter_version("0.4.2");
        let now = entry.registered_at + std::time::Duration::from_secs(12);
        for source in [SOURCE_MDNS, SOURCE_HTTP, SOURCE_RELAY] {
            entry
                .metadata
                .insert(REGISTRY_SOURCE_METADATA_KEY.into(), source.into());
            assert_eq!(
                read_declaration(&entry, now),
                Declaration::Missing(MissingDeclaration::Upgrade),
                "{source}",
            );
        }
    }

    #[test]
    fn display_names_lose_the_paths_inside_them() {
        let mut entry = ServiceEntry::new("blender", "127.0.0.1", 9);
        entry.display_name = Some("Blender (/Users/alice/work/city.blend)".into());
        assert_eq!(sanitized_display_name(&entry), "Blender (<path>)");
        entry.display_name = Some("Blender 4.2".into());
        assert_eq!(sanitized_display_name(&entry), "Blender 4.2");
    }
}
