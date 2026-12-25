use std::collections::BTreeMap;
use std::path::Path;

use meshy_dcc_models::DccName;
use serde::Serialize;
use serde_json::Value;

use super::{InstallError, InstallService, catalog};
use crate::domain::install::{InstallPlanError, normalized_dcc_key, policy};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DccTypesCatalog {
    pub total: usize,
    pub dcc_types: Vec<DccTypeSummary>,
    pub custom_types_supported: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DccTypeSummary {
    pub dcc_type: String,
    pub adapters: Vec<DccAdapterSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DccAdapterSummary {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub catalog_install_available: bool,
    /// Set when Meshy DCC Core is too old to install this connector: the
    /// version to update to first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_core_version: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub supported_platforms: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_core_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_kind: Option<UnavailableKind>,
    /// Installed into each project (`install --project`) rather than once per computer.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub per_project: bool,
    /// Tagged `experimental`: built and tested without the host itself.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub experimental: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableKind {
    Planned,
    UnsupportedPlatform,
    CoreUpgradeRequired,
    Revoked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Presence {
    Present,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CatalogPresence {
    Present,
    Absent,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PackageInstallation {
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum AdapterImport {
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProjectBootstrap {
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RegistryRegistration {
    Present,
    Absent,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DirectReadiness {
    Ready,
    NotReady,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ExactInstanceCall {
    NotRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RealHostEffect {
    NotVerified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Uncertainty {
    Version,
    CustomFork,
    RealHost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct DiscoveryNextAction {
    id: String,
    /// Empty for an action that only reports to the user; `reason` says why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    command: Vec<String>,
    requires_consent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DccDiscoveryDecision {
    schema_version: u8,
    dcc_type: String,
    live_instances: Option<usize>,
    public_adapter: Presence,
    released_catalog: CatalogPresence,
    package_installation: PackageInstallation,
    adapter_import: AdapterImport,
    project_bootstrap: ProjectBootstrap,
    registry_registration: RegistryRegistration,
    direct_readiness: DirectReadiness,
    gateway_capability_index: Presence,
    search_hit: Presence,
    exact_instance_call: ExactInstanceCall,
    real_host_effect: RealHostEffect,
    uncertainties: Vec<Uncertainty>,
    failure_stage: Option<String>,
    failure_reason: Option<String>,
    next_action: DiscoveryNextAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RuntimeObservation {
    live_instances: usize,
    registry_registration: RegistryRegistration,
    direct_readiness: DirectReadiness,
}

impl InstallService {
    /// List adapter-backed DCC types from the bundled or explicitly supplied catalog.
    pub fn dcc_types(&self, catalog_path: Option<&Path>) -> Result<DccTypesCatalog, InstallError> {
        self.adapter_summaries(catalog_path, catalog::current_platform(), false)
    }

    /// Include availability details for the management page only.
    pub fn connector_types(
        &self,
        catalog_path: Option<&Path>,
    ) -> Result<DccTypesCatalog, InstallError> {
        self.adapter_summaries(catalog_path, catalog::current_platform(), true)
    }

    fn adapter_summaries(
        &self,
        catalog_path: Option<&Path>,
        platform: &str,
        details: bool,
    ) -> Result<DccTypesCatalog, InstallError> {
        let mut entries = self.load_catalog_for_any_platform(catalog_path)?.entries;
        let mut grouped: BTreeMap<String, BTreeMap<String, DccAdapterSummary>> = BTreeMap::new();
        let mut canonical_by_normalized: BTreeMap<String, String> = BTreeMap::new();

        for entry in entries.iter_mut().filter(|entry| {
            entry
                .tags
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case("adapter"))
        }) {
            // Remember the publisher's decision before selection can mark an
            // otherwise available package unavailable on this machine.
            let publisher_block = match entry.policy.as_ref().map(|p| p.installation.as_str()) {
                Some("not_available") => Some(UnavailableKind::Planned),
                None | Some("available") => None,
                _ => Some(UnavailableKind::Revoked),
            };
            catalog::select_platform(entry, platform);
            let validation = policy::validate(entry);
            let available = entry.install.is_some() && validation.is_ok();
            let adapter = DccAdapterSummary {
                name: entry.name.clone(),
                version: entry.version.clone(),
                url: entry.url.clone(),
                catalog_install_available: available,
                required_core_version: match &validation {
                    Err(InstallPlanError::IncompatibleCoreVersion { required, .. })
                        if entry.install.is_some() =>
                    {
                        Some(required.clone())
                    }
                    _ => None,
                },
                supported_platforms: entry
                    .install
                    .as_ref()
                    .filter(|_| details)
                    .map(|install| install.platforms.keys().cloned().collect())
                    .unwrap_or_default(),
                min_core_version: entry.min_core_version.clone().filter(|_| details),
                unavailable_kind: if details && !available {
                    publisher_block.or(Some(match validation {
                        Err(InstallPlanError::NotAvailable { .. }) => {
                            UnavailableKind::UnsupportedPlatform
                        }
                        Err(InstallPlanError::IncompatibleCoreVersion { .. }) => {
                            UnavailableKind::CoreUpgradeRequired
                        }
                        Ok(()) => UnavailableKind::Planned,
                        Err(_) => UnavailableKind::Revoked,
                    }))
                } else {
                    None
                },
                per_project: entry.install.as_ref().is_some_and(|install| {
                    install
                        .host
                        .iter()
                        .chain(install.platforms.values().filter_map(|p| p.host.as_ref()))
                        .any(|host| !host.project_steps.is_empty())
                }),
                experimental: entry
                    .tags
                    .iter()
                    .any(|tag| tag.eq_ignore_ascii_case("experimental")),
            };
            for dcc_type in &entry.dcc {
                let parsed = DccName::parse(dcc_type).to_string();
                let normalized = normalized_dcc_key(&parsed);
                if normalized.is_empty() {
                    continue;
                }
                let canonical = canonical_by_normalized
                    .entry(normalized)
                    .or_insert_with(|| parsed.clone())
                    .clone();
                grouped
                    .entry(canonical)
                    .or_default()
                    .insert(adapter.name.clone(), adapter.clone());
            }
        }

        let dcc_types = grouped
            .into_iter()
            .map(|(dcc_type, adapters)| DccTypeSummary {
                dcc_type,
                adapters: adapters.into_values().collect(),
            })
            .collect::<Vec<_>>();

        Ok(DccTypesCatalog {
            total: dcc_types.len(),
            dcc_types,
            custom_types_supported: true,
        })
    }

    pub fn discovery_decision(
        &self,
        catalog_path: Option<&std::path::Path>,
        requested_dcc_type: &str,
        inventory: Option<&Value>,
        project: Option<&std::path::Path>,
    ) -> DccDiscoveryDecision {
        let Some(canonical_dcc) = validated_dcc_type(requested_dcc_type) else {
            return failure_decision(
                "unknown",
                Presence::Unknown,
                CatalogPresence::Unknown,
                None,
                "input_validation",
                "INVALID_DCC_TYPE",
                inspect_catalog_action(),
            );
        };
        let requested_key = normalized_dcc_key(&canonical_dcc);
        let runtime = inventory.map(|value| observe_runtime(value, &requested_key));

        let entries = self.load_entries(catalog_path);
        let entries = match entries {
            Ok(entries) => entries,
            Err(_) => {
                return failure_decision(
                    &canonical_dcc,
                    Presence::Unknown,
                    CatalogPresence::Unknown,
                    runtime,
                    "catalog_load",
                    "CATALOG_LOAD_FAILED",
                    inspect_catalog_action(),
                );
            }
        };
        let adapter = entries.iter().find(|entry| {
            entry
                .tags
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case("adapter"))
                && entry.dcc.iter().any(|dcc| {
                    let parsed = DccName::parse(dcc).to_string();
                    normalized_dcc_key(&parsed) == requested_key
                })
        });
        let public_adapter = if catalog_path.is_none() && adapter.is_some() {
            Presence::Present
        } else {
            Presence::Unknown
        };
        let released_catalog = if catalog_path.is_some() {
            CatalogPresence::Unknown
        } else if adapter.is_some() {
            CatalogPresence::Present
        } else {
            CatalogPresence::Absent
        };
        let Some(runtime) = runtime else {
            return failure_decision(
                &canonical_dcc,
                public_adapter,
                released_catalog,
                None,
                "registry_read",
                "REGISTRY_READ_FAILED",
                doctor_action(),
            );
        };
        let live_instances = runtime.live_instances;
        let direct_readiness = runtime.direct_readiness;
        let instructions_url = if catalog_path.is_none() {
            adapter
                .and_then(|entry| entry.install.as_ref())
                .and_then(|install| install.instructions_url.clone())
        } else {
            None
        };
        let next_action = if direct_readiness == DirectReadiness::Ready {
            search_action(&canonical_dcc)
        } else if live_instances > 0 {
            wait_ready_action(&canonical_dcc)
        } else if let Some(project) = project.filter(|project| {
            crate::application::gateway_ensure::default_registry_dir().is_ok_and(|registry| {
                crate::application::instance_launch::plan::resolvable(
                    &canonical_dcc,
                    project,
                    &registry,
                )
            })
        }) {
            // Zero instances with a validated launch plan is exactly the gap
            // `start-instance` closes: launch the recorded host bound to this
            // project instead of asking the operator to open it by hand.
            start_instance_action(&canonical_dcc, project)
        } else if catalog_path.is_none()
            && adapter.is_some_and(|entry| {
                entry.install.is_some() && crate::domain::install::policy::validate(entry).is_ok()
            })
        {
            // A host whose plugin lives in the project installs per project.
            let per_project = adapter
                .and_then(|entry| entry.install.as_ref()?.host.as_ref())
                .is_some_and(|host| !host.project_steps.is_empty());
            install_plan_action(
                &canonical_dcc,
                project.filter(|_| per_project),
                instructions_url,
            )
        } else if let Some(error) = adapter
            .filter(|_| catalog_path.is_none())
            .and_then(|entry| crate::domain::install::policy::validate(entry).err())
        {
            // Pointing back at `dcc-types` here sent agents in a loop.
            unavailable_action(error.to_string())
        } else {
            inspect_catalog_action()
        };
        let (failure_stage, failure_reason) = if adapter.is_none() {
            (
                Some("catalog_lookup".to_string()),
                Some("CATALOG_ENTRY_NOT_FOUND".to_string()),
            )
        } else if next_action.id == UNAVAILABLE_ACTION {
            (
                Some("catalog_policy".to_string()),
                Some("ADAPTER_NOT_AVAILABLE".to_string()),
            )
        } else if direct_readiness == DirectReadiness::NotReady {
            (
                Some("direct_readiness".to_string()),
                Some("INSTANCE_NOT_READY".to_string()),
            )
        } else {
            (None, None)
        };

        DccDiscoveryDecision {
            schema_version: 1,
            dcc_type: canonical_dcc,
            live_instances: Some(live_instances),
            public_adapter,
            released_catalog,
            package_installation: PackageInstallation::Unknown,
            adapter_import: AdapterImport::Unknown,
            project_bootstrap: ProjectBootstrap::Unknown,
            registry_registration: runtime.registry_registration,
            direct_readiness,
            gateway_capability_index: Presence::Unknown,
            search_hit: Presence::Unknown,
            exact_instance_call: ExactInstanceCall::NotRun,
            real_host_effect: RealHostEffect::NotVerified,
            uncertainties: vec![
                Uncertainty::Version,
                Uncertainty::CustomFork,
                Uncertainty::RealHost,
            ],
            failure_stage,
            failure_reason,
            next_action,
        }
    }
}

fn validated_dcc_type(requested: &str) -> Option<String> {
    if requested.trim() != requested
        || requested.is_empty()
        || requested.chars().count() > 64
        || requested
            .chars()
            .any(|character| character.is_control() || matches!(character, '/' | '\\' | ':'))
    {
        return None;
    }

    let canonical = DccName::parse(requested).to_string();
    (!canonical.is_empty() && canonical.chars().count() <= 64).then_some(canonical)
}

fn observe_runtime(inventory: &Value, requested_key: &str) -> RuntimeObservation {
    let matching_instances = inventory
        .get("instances")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|instance| {
            instance
                .get("dcc_type")
                .and_then(Value::as_str)
                .map(|dcc| {
                    let parsed = DccName::parse(dcc).to_string();
                    normalized_dcc_key(&parsed) == requested_key
                })
                .unwrap_or(false)
        })
        .collect::<Vec<_>>();
    let live_instances = matching_instances.len();
    let ready_instances = matching_instances
        .iter()
        .filter(|instance| {
            instance
                .pointer("/direct_control/ready")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .count();

    RuntimeObservation {
        live_instances,
        registry_registration: if live_instances > 0 {
            RegistryRegistration::Present
        } else {
            RegistryRegistration::Absent
        },
        direct_readiness: if live_instances == 0 {
            DirectReadiness::Unknown
        } else if ready_instances > 0 {
            DirectReadiness::Ready
        } else {
            DirectReadiness::NotReady
        },
    }
}

fn failure_decision(
    dcc_type: &str,
    public_adapter: Presence,
    released_catalog: CatalogPresence,
    runtime: Option<RuntimeObservation>,
    failure_stage: &str,
    failure_reason: &str,
    next_action: DiscoveryNextAction,
) -> DccDiscoveryDecision {
    DccDiscoveryDecision {
        schema_version: 1,
        dcc_type: dcc_type.to_string(),
        live_instances: runtime.map(|observation| observation.live_instances),
        public_adapter,
        released_catalog,
        package_installation: PackageInstallation::Unknown,
        adapter_import: AdapterImport::Unknown,
        project_bootstrap: ProjectBootstrap::Unknown,
        registry_registration: runtime
            .map(|observation| observation.registry_registration)
            .unwrap_or(RegistryRegistration::Unknown),
        direct_readiness: runtime
            .map(|observation| observation.direct_readiness)
            .unwrap_or(DirectReadiness::Unknown),
        gateway_capability_index: Presence::Unknown,
        search_hit: Presence::Unknown,
        exact_instance_call: ExactInstanceCall::NotRun,
        real_host_effect: RealHostEffect::NotVerified,
        uncertainties: vec![
            Uncertainty::Version,
            Uncertainty::CustomFork,
            Uncertainty::RealHost,
        ],
        failure_stage: Some(failure_stage.to_string()),
        failure_reason: Some(failure_reason.to_string()),
        next_action,
    }
}

fn install_plan_action(
    dcc_type: &str,
    project: Option<&std::path::Path>,
    instructions_url: Option<String>,
) -> DiscoveryNextAction {
    let mut command = vec![
        "meshy-dcc".to_string(),
        "--output".to_string(),
        "json".to_string(),
        "--non-interactive".to_string(),
        "install".to_string(),
        "--dcc-type".to_string(),
        dcc_type.to_string(),
    ];
    if let Some(project) = project {
        command.push("--project".to_string());
        command.push(project.display().to_string());
    }
    DiscoveryNextAction {
        id: "plan_install".to_string(),
        command,
        requires_consent: false,
        instructions_url,
        reason: None,
    }
}

fn search_action(dcc_type: &str) -> DiscoveryNextAction {
    DiscoveryNextAction {
        id: "search_capabilities".to_string(),
        command: vec![
            "meshy-dcc".to_string(),
            "--output".to_string(),
            "json".to_string(),
            "search".to_string(),
            "--dcc-type".to_string(),
            dcc_type.to_string(),
        ],
        requires_consent: false,
        instructions_url: None,
        reason: None,
    }
}

fn start_instance_action(dcc_type: &str, project: &std::path::Path) -> DiscoveryNextAction {
    DiscoveryNextAction {
        id: "start_instance".to_string(),
        command: vec![
            "meshy-dcc".to_string(),
            "--output".to_string(),
            "json".to_string(),
            "--non-interactive".to_string(),
            "start-instance".to_string(),
            "--dcc-type".to_string(),
            dcc_type.to_string(),
            "--project".to_string(),
            project.display().to_string(),
            "--wait-ready".to_string(),
            "--yes".to_string(),
        ],
        requires_consent: true,
        instructions_url: None,
        reason: None,
    }
}

fn wait_ready_action(dcc_type: &str) -> DiscoveryNextAction {
    DiscoveryNextAction {
        id: "wait_ready".to_string(),
        command: vec![
            "meshy-dcc".to_string(),
            "--output".to_string(),
            "json".to_string(),
            "wait-ready".to_string(),
            "--dcc-type".to_string(),
            dcc_type.to_string(),
        ],
        requires_consent: false,
        instructions_url: None,
        reason: None,
    }
}

const UNAVAILABLE_ACTION: &str = "report_unavailable";

/// Nothing to run: the catalog lists the adapter but it cannot be installed.
fn unavailable_action(reason: String) -> DiscoveryNextAction {
    DiscoveryNextAction {
        id: UNAVAILABLE_ACTION.to_string(),
        command: Vec::new(),
        requires_consent: false,
        instructions_url: None,
        reason: Some(reason),
    }
}

fn inspect_catalog_action() -> DiscoveryNextAction {
    DiscoveryNextAction {
        id: "inspect_catalog".to_string(),
        command: vec![
            "meshy-dcc".to_string(),
            "--output".to_string(),
            "json".to_string(),
            "--non-interactive".to_string(),
            "dcc-types".to_string(),
        ],
        requires_consent: false,
        instructions_url: None,
        reason: None,
    }
}

fn doctor_action() -> DiscoveryNextAction {
    DiscoveryNextAction {
        id: "inspect_registry".to_string(),
        command: vec![
            "meshy-dcc".to_string(),
            "--output".to_string(),
            "json".to_string(),
            "doctor".to_string(),
        ],
        requires_consent: false,
        instructions_url: None,
        reason: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::install::catalog::ResolvedCatalog;
    use crate::domain::install_catalog::{CatalogProvenance, CatalogSource};
    use serde_json::json;

    #[test]
    fn official_discovery_only_recommends_install_for_available_compatible_entries() {
        for dcc in ["maya", "photoshop"] {
            for (fields, expected_action) in [
                (
                    json!({"policy": {"installation": "available"}}),
                    "plan_install",
                ),
                (
                    json!({"policy": {"installation": "not_available"}}),
                    "report_unavailable",
                ),
                (
                    json!({"policy": {"installation": "revoked"}}),
                    "report_unavailable",
                ),
                (json!({"min_core_version": "999.0.0"}), "report_unavailable"),
                (json!({"min_core_version": "invalid"}), "report_unavailable"),
            ] {
                let mut entry = json!({
                    "name": format!("meshy-dcc-{dcc}"),
                    "description": "Official catalog fixture",
                    "dcc": [dcc],
                    "tags": ["adapter"],
                    "install": {"type": "path", "url": "unused"},
                });
                entry
                    .as_object_mut()
                    .unwrap()
                    .extend(fields.as_object().unwrap().clone());
                let mut service = InstallService::bundled();
                service.catalog_snapshot = Some(ResolvedCatalog {
                    entries: vec![serde_json::from_value(entry).unwrap()],
                    provenance: CatalogProvenance::local(CatalogSource::Remote),
                });
                let decision =
                    service.discovery_decision(None, dcc, Some(&json!({"instances": []})), None);
                assert_eq!(decision.next_action.id, expected_action, "{dcc}: {fields}");
                if expected_action == UNAVAILABLE_ACTION {
                    assert!(decision.next_action.command.is_empty());
                    assert!(decision.next_action.reason.is_some(), "{dcc}: {fields}");
                    assert_eq!(
                        decision.failure_reason.as_deref(),
                        Some("ADAPTER_NOT_AVAILABLE")
                    );
                }
                assert_eq!(decision.released_catalog, CatalogPresence::Present);
                assert_eq!(decision.live_instances, Some(0));
            }
        }
    }

    #[test]
    fn availability_preserves_publisher_policy_and_legacy_fields() {
        for (platform, policy, minimum, expected) in [
            ("windows-x86_64", "available", "0.1.0", None),
            (
                "macos-arm64",
                "available",
                "0.1.0",
                Some("unsupported_platform"),
            ),
            (
                "windows-x86_64",
                "available",
                "999.0.0",
                Some("core_upgrade_required"),
            ),
            ("macos-arm64", "not_available", "999.0.0", Some("planned")),
            ("macos-arm64", "revoked", "0.1.0", Some("revoked")),
            ("windows-x86_64", "revoked", "0.1.0", Some("revoked")),
        ] {
            let entry = serde_json::from_value(json!({
                "name": "meshy-dcc-example", "description": "Fixture",
                "tags": ["adapter"], "dcc": ["example"], "version": "1.0.0",
                "policy": { "installation": policy }, "min_core_version": minimum,
                "install": { "type": "host-package", "platforms": {
                    "windows-x86_64": { "url": "unused", "sha256": "unused" }
                }}
            }))
            .unwrap();
            let mut service = InstallService::bundled();
            service.catalog_snapshot = Some(ResolvedCatalog {
                entries: vec![entry],
                provenance: CatalogProvenance::local(CatalogSource::Remote),
            });
            let listing = service.adapter_summaries(None, platform, true).unwrap();
            let mut adapter = serde_json::to_value(&listing.dcc_types[0].adapters[0]).unwrap();
            assert_eq!(adapter["catalog_install_available"], expected.is_none());
            assert_eq!(adapter["unavailable_kind"], json!(expected));
            assert_eq!(adapter["supported_platforms"], json!(["windows-x86_64"]));
            assert_eq!(adapter["min_core_version"], minimum);
            for key in [
                "supported_platforms",
                "unavailable_kind",
                "min_core_version",
            ] {
                adapter.as_object_mut().unwrap().remove(key);
            }
            let legacy = service.adapter_summaries(None, platform, false).unwrap();
            assert_eq!(
                adapter,
                serde_json::to_value(&legacy.dcc_types[0].adapters[0]).unwrap()
            );
        }
    }

    #[test]
    fn dcc_types_marks_experimental_adapters() {
        let entry = |dcc: &str, tags: serde_json::Value| {
            serde_json::from_value(json!({
                "name": format!("meshy-dcc-{dcc}"),
                "description": "Catalog fixture",
                "dcc": [dcc],
                "tags": tags,
            }))
            .unwrap()
        };
        let mut service = InstallService::bundled();
        service.catalog_snapshot = Some(ResolvedCatalog {
            entries: vec![
                entry("maya", json!(["adapter", "Experimental"])),
                entry("blender", json!(["adapter"])),
            ],
            provenance: CatalogProvenance::local(CatalogSource::Remote),
        });
        let types = serde_json::to_value(service.dcc_types(None).unwrap()).unwrap();
        let adapter = |dcc: &str| {
            types["dcc_types"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["dcc_type"] == dcc)
                .unwrap()["adapters"][0]
                .clone()
        };
        assert_eq!(adapter("maya")["experimental"], true);
        assert!(adapter("blender").get("experimental").is_none());
    }
}
