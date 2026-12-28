//! `GET /webapp/v1/status`: the version, whether a Meshy account is
//! connected, and for each DCC what the website should do with it.
//!
//! The website decides nothing from local state itself: this module turns the
//! import service's targets (live instances, installed connectors, the
//! connectors this system can install) and the website import switch into
//! one conclusion per DCC. The website's own fallback, its older Send To
//! plugins, appears only here as [`DccAction::Legacy`]; the import service
//! knows nothing of it.

use std::collections::BTreeMap;

use serde::Serialize;

use meshy_dcc_cloud::import_params::{MAX_IDENTIFIER_LEN, is_identifier};
use meshy_dcc_gateway::account::AccountState;
use meshy_dcc_gateway::import::{
    HOST_RESTART_REQUIRED, HostRunState, ImportTarget, InstallCommand, InstalledDccInfo,
    TargetsResponse, UnsupportedReason, dcc_key, install_command,
};

use crate::IMPORT_NOT_ENABLED;
use crate::diagnostics::adapter_version;

/// Version of the `/webapp/v1` routes. The management page's import routes
/// keep their own ([`meshy_dcc_gateway::import::IMPORT_PROTOCOL_VERSION`]).
pub const WEBAPP_PROTOCOL_VERSION: u32 = 3;

/// Response for `GET /webapp/v1/status`. Holds no filesystem path, no
/// account identity, no token and no install ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusResponse {
    pub protocol_version: u32,
    pub core_version: String,
    /// The local management page on the gateway's loopback listener (with
    /// the default admin path, the page `meshy-dcc ui` opens:
    /// `http://127.0.0.1:19765/admin`); left out when the gateway serves
    /// none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_url: Option<String>,
    /// The credential file holds a Meshy sign-in (an expired access token
    /// counts); never `MESHY_API_KEY`.
    pub account_connected: bool,
    /// Whether that sign-in can import now: `signed_out`, `signed_in`, or
    /// `reauth_required` when the user has to sign in again: Meshy refused
    /// the refresh token, or the access token is due for renewal and cannot
    /// be renewed (the last refresh failed, or there is no refresh token).
    /// Never `MESHY_API_KEY`.
    pub account_state: AccountState,
    pub dccs: Vec<DccStatus>,
}

/// What the website does for one DCC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DccAction {
    /// Send the import to one of `instances`.
    Import,
    /// Not running; Meshy DCC can start it for the import.
    Launch,
    /// Not connected; the user has to open it (or its project) first, or
    /// restart it when it is open without its connector.
    Open,
    /// Meshy DCC cannot import into it now: only the website's older Send
    /// To plugin can.
    Legacy,
}

/// One DCC in `GET /webapp/v1/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DccStatus {
    pub dcc_type: String,
    pub display_name: String,
    pub action: DccAction,
    /// Why, as an error code; `null` for [`DccAction::Import`].
    pub reason: Option<&'static str>,
    /// The command that installs or upgrades the connector, when that helps.
    pub command: Option<String>,
    /// The connector's declared formats, when every listed instance declared
    /// the same.
    pub formats: Option<Vec<String>>,
    pub accepts_animation: Option<bool>,
    /// Whether the connector imports every animation of a file, when every
    /// listed instance declared the same; left out otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accepts_multiple_animations: Option<bool>,
    /// The connector's version: the one every live instance registered, else
    /// the installed one. Left out when neither is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_version: Option<String>,
    /// The live instances to import into; empty unless [`DccAction::Import`].
    pub instances: Vec<DccInstance>,
}

/// A live instance the website can import into.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DccInstance {
    pub instance_id: String,
    pub instance_short: String,
    pub display_name: String,
    pub host_version: Option<String>,
    /// The instance's connector version; left out when it registered none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_version: Option<String>,
    /// Whether the instance's connector imports every animation of a file;
    /// left out when it does not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accepts_multiple_animations: Option<bool>,
    pub status: String,
}

impl From<&ImportTarget> for DccInstance {
    fn from(target: &ImportTarget) -> Self {
        Self {
            instance_id: target.instance_id.clone(),
            instance_short: target.instance_short.clone(),
            display_name: target.display_name.clone(),
            host_version: target.host_version.clone(),
            adapter_version: target.adapter_version.as_deref().and_then(adapter_version),
            accepts_multiple_animations: accepts_multiple_animations(target),
            status: target.status.clone(),
        }
    }
}

/// What `target`'s connector declared about files with several animations.
fn accepts_multiple_animations(target: &ImportTarget) -> Option<bool> {
    target.import_contract.as_ref()?.accepts_multiple_animations
}

/// Reasons a live instance cannot import, the one to report first.
const LEGACY_REASONS: [UnsupportedReason; 3] = [
    UnsupportedReason::CoreUpgradeRequired,
    UnsupportedReason::AdapterCapabilityInvalid,
    UnsupportedReason::AdapterUpgradeRequired,
];

/// Every DCC the targets know of, sorted by DCC type, with its conclusion.
#[must_use]
pub fn dcc_statuses(import_enabled: bool, targets: &TargetsResponse) -> Vec<DccStatus> {
    let mut dccs: BTreeMap<String, Facts<'_>> = BTreeMap::new();
    for connector in &targets.install_commands {
        if let Some(facts) = facts_of(&mut dccs, &connector.dcc_type) {
            facts.published = Some(connector);
        }
    }
    for installed in targets.installed_dccs.iter().filter(|dcc| dcc.installed) {
        if let Some(facts) = facts_of(&mut dccs, &installed.dcc_type) {
            facts.installed = Some(installed);
        }
    }
    for instance in &targets.instances {
        if let Some(facts) = facts_of(&mut dccs, &instance.dcc_type) {
            facts.instances.push(instance);
        }
    }
    let mut statuses: Vec<DccStatus> = dccs
        .values()
        .filter_map(|facts| facts.status(import_enabled))
        .collect();
    statuses.sort_by(|a, b| a.dcc_type.cmp(&b.dcc_type));
    statuses
}

/// The facts of the DCC `dcc_type` names, however it is spelled
/// (`substance3d-painter`, `Substance3D_Painter`), as `/import` matches it;
/// none for an empty name.
fn facts_of<'m, 'a>(
    dccs: &'m mut BTreeMap<String, Facts<'a>>,
    dcc_type: &str,
) -> Option<&'m mut Facts<'a>> {
    let key = dcc_key(dcc_type);
    (!key.is_empty()).then(|| dccs.entry(key).or_default())
}

/// What the targets say about one DCC.
#[derive(Default)]
struct Facts<'a> {
    /// The catalog publishes its connector for this system.
    published: Option<&'a InstallCommand>,
    installed: Option<&'a InstalledDccInfo>,
    instances: Vec<&'a ImportTarget>,
}

impl Facts<'_> {
    /// The DCC type as the catalog spells it, else the install, else the
    /// first instance; trimmed and in lower case.
    fn dcc_type(&self) -> String {
        self.published
            .map(|connector| connector.dcc_type.as_str())
            .or_else(|| self.installed.map(|dcc| dcc.dcc_type.as_str()))
            .or_else(|| {
                self.instances
                    .first()
                    .map(|target| target.dcc_type.as_str())
            })
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    }

    /// Whether the connector installs into a project: how it is installed,
    /// else the catalog's word.
    fn per_project(&self) -> bool {
        self.installed.map_or_else(
            || self.published.is_some_and(|dcc| dcc.per_project),
            |dcc| dcc.per_project,
        )
    }

    /// The connector version every live instance registered, else the
    /// installed one.
    fn adapter_version(&self) -> Option<String> {
        let mut versions = self
            .instances
            .iter()
            .map(|target| target.adapter_version.as_deref());
        let live = match versions.next() {
            Some(first) => versions
                .all(|version| version == first)
                .then_some(first)
                .flatten(),
            None => None,
        };
        live.or_else(|| {
            self.installed
                .and_then(|dcc| dcc.adapter_version.as_deref())
        })
        .and_then(adapter_version)
    }

    /// The conclusion, in order; `None` when every live instance declines
    /// imports (`scene_import: false`).
    fn status(&self, import_enabled: bool) -> Option<DccStatus> {
        if !self.instances.is_empty()
            && self
                .instances
                .iter()
                .all(|target| target.reason == Some(UnsupportedReason::ImportNotSupported))
        {
            return None;
        }
        let dcc_type = self.dcc_type();
        let mut status = DccStatus {
            display_name: meshy_dcc_models::DccName::parse(&dcc_type)
                .display_name()
                .to_string(),
            dcc_type,
            action: DccAction::Legacy,
            reason: None,
            command: None,
            formats: None,
            accepts_animation: None,
            accepts_multiple_animations: None,
            adapter_version: self.adapter_version(),
            instances: Vec::new(),
        };
        // 1. Website imports are off.
        if !import_enabled {
            status.reason = Some(IMPORT_NOT_ENABLED);
            return Some(status);
        }
        // 2. Live instances that import, or may declare in a moment.
        let importable: Vec<&ImportTarget> = self
            .instances
            .iter()
            .copied()
            .filter(|target| target.import_supported || target.awaiting_declaration)
            .collect();
        if !importable.is_empty() {
            status.action = DccAction::Import;
            if let Some((formats, accepts_animation)) = common_declaration(&importable) {
                status.formats = Some(formats);
                status.accepts_animation = Some(accepts_animation);
            }
            let multiple = accepts_multiple_animations(importable[0]);
            status.accepts_multiple_animations = multiple.filter(|_| {
                importable
                    .iter()
                    .all(|target| accepts_multiple_animations(target) == multiple)
            });
            status.instances = importable.into_iter().map(DccInstance::from).collect();
            return Some(status);
        }
        // 3. Live instances, none of which imports.
        if !self.instances.is_empty() {
            let reason = LEGACY_REASONS
                .into_iter()
                .find(|reason| {
                    self.instances
                        .iter()
                        .any(|target| target.reason == Some(*reason))
                })
                .unwrap_or(UnsupportedReason::AdapterUpgradeRequired);
            status.reason = Some(reason.as_str());
            if reason.needs_connector_upgrade() {
                status.command = self.command(&status.dcc_type);
            }
            return Some(status);
        }
        // 4. Installed, not connected: started for the import only when it is
        // not already open.
        if let Some(installed) = self.installed {
            (status.action, status.reason) = if installed.per_project {
                (DccAction::Open, Some("project_host_not_running"))
            } else if installed.run_state == HostRunState::RestartRequired {
                (DccAction::Open, Some(HOST_RESTART_REQUIRED))
            } else if installed.can_auto_launch && installed.run_state == HostRunState::NotRunning {
                (DccAction::Launch, Some("host_not_running"))
            } else {
                (DccAction::Open, Some("host_not_running"))
            };
            return Some(status);
        }
        // 5. Not installed.
        status.reason = Some("adapter_not_installed");
        status.command = self.command(&status.dcc_type);
        Some(status)
    }

    /// The command that installs or upgrades the `dcc_type` connector, only
    /// for a DCC type that `/import` and `meshy-dcc install` take: a lower
    /// case letter or digit, then letters, digits, `_` or `-`, at most 64
    /// bytes. Every command then fits the one the website shows
    /// (`^meshy-dcc install --dcc-type [a-z0-9_-]+( --project <project-folder>)? --execute$`).
    fn command(&self, dcc_type: &str) -> Option<String> {
        let fits = is_identifier(dcc_type, MAX_IDENTIFIER_LEN)
            && !dcc_type.bytes().any(|b| b.is_ascii_uppercase());
        fits.then(|| install_command(dcc_type, self.per_project()))
    }
}

/// The formats and animation every one of `instances` declared, when all of
/// them declared and agree.
fn common_declaration(instances: &[&ImportTarget]) -> Option<(Vec<String>, bool)> {
    let mut contracts = instances.iter().map(|target| {
        target
            .import_contract
            .as_ref()
            .filter(|_| !target.awaiting_declaration)
    });
    let first = contracts.next()??;
    contracts
        .all(|contract| {
            contract.is_some_and(|contract| {
                contract.formats == first.formats
                    && contract.accepts_animation == first.accepts_animation
            })
        })
        .then(|| (first.formats.clone(), first.accepts_animation))
}
