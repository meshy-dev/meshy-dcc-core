//! Request and response types of the import routes.

use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub use meshy_dcc_cloud::import_params::{ConflictPolicy, PrivateValue};
pub use meshy_dcc_lifecycle::application::instance_launch::{
    HostProcess, HostProcesses, HostRunState,
};

/// Version of the import routes' request and response shapes.
pub const IMPORT_PROTOCOL_VERSION: u32 = 2;

/// What a non-interactive import (nobody at this machine can answer a
/// question mid-import, as for an import from the Meshy website) passes as
/// `extra.conflict_policy` to a connector that declares
/// `supports_project_open_options`.
///
/// `ask`: a connector with a project open answers `needs_action`, and the
/// job ends with `project_already_open` (or `import_failed` for another
/// question) instead of waiting. Importing the model into the open project
/// as a resource (`import_resource`) is the alternative; a real host check
/// found it does not work for meshes, so it is not used. Switching between
/// the two changes only this constant.
pub const NON_INTERACTIVE_CONFLICT_POLICY: ConflictPolicy = ConflictPolicy::Ask;

/// Default and largest asset file size in megabytes (1 GiB).
pub const DEFAULT_MAX_FILE_SIZE_MB: u64 = meshy_dcc_cloud::import_params::MAX_IMPORT_FILE_SIZE_MB;

/// What a connector declared it can import (`capabilities.scene_import`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportContract {
    /// Formats in the connector's order of preference.
    pub formats: Vec<String>,
    pub accepts_animation: bool,
    /// Whether every animation of a file is imported; left out when the
    /// connector does not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accepts_multiple_animations: Option<bool>,
    pub max_file_size_mb: u64,
    pub supports_project_open_options: bool,
}

/// A connector's `scene_import` declaration: its contract and the skill and
/// tool that import into the scene. Never serialized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneImportDeclaration {
    pub contract: ImportContract,
    /// Skill loaded before the import tool is called.
    pub skill: String,
    /// Backend tool name, without an instance prefix.
    pub tool: String,
}

/// Why a live instance cannot take imports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnsupportedReason {
    /// The connector declares no `scene_import`.
    AdapterUpgradeRequired,
    /// The declaration is malformed.
    AdapterCapabilityInvalid,
    /// The connector declares `scene_import: false`.
    ImportNotSupported,
    /// The declaration's version is newer than this core reads.
    CoreUpgradeRequired,
}

impl UnsupportedReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AdapterUpgradeRequired => "adapter_upgrade_required",
            Self::AdapterCapabilityInvalid => "adapter_capability_invalid",
            Self::ImportNotSupported => "import_not_supported",
            Self::CoreUpgradeRequired => "core_upgrade_required",
        }
    }

    /// Whether upgrading the connector fixes it (the reason carries a command).
    #[must_use]
    pub const fn needs_connector_upgrade(self) -> bool {
        matches!(
            self,
            Self::AdapterUpgradeRequired | Self::AdapterCapabilityInvalid
        )
    }
}

/// A live instance as `GET <surface>/targets` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportTarget {
    pub instance_id: String,
    pub instance_short: String,
    pub dcc_type: String,
    pub display_name: String,
    pub host_version: Option<String>,
    pub adapter_version: Option<String>,
    pub status: String,
    pub import_supported: bool,
    pub unsupported_reason: Option<String>,
    pub upgrade_command: Option<String>,
    pub import_contract: Option<ImportContract>,
    /// The declaration behind `import_contract`, when the instance can import.
    #[serde(skip)]
    pub declaration: Option<SceneImportDeclaration>,
    /// A heartbeat may still bring this instance's declaration. The job
    /// checks the registration deadline before waiting.
    #[serde(skip)]
    pub awaiting_declaration: bool,
    #[serde(skip)]
    pub reason: Option<UnsupportedReason>,
}

/// Summary of an installed DCC adapter (strictly free of local filesystem paths).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledDccInfo {
    pub dcc_type: String,
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_version: Option<String>,
    pub per_project: bool,
    pub can_auto_launch: bool,
    pub installed: bool,
    /// When the connector was installed. Never serialized.
    #[serde(skip)]
    pub installed_at: Option<SystemTime>,
    /// Whether the host is open, looked up only for a host that can be
    /// started and has no instance. Never serialized.
    #[serde(skip)]
    pub run_state: HostRunState,
}

/// The command that installs or upgrades one connector on this system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallCommand {
    pub dcc_type: String,
    pub per_project: bool,
    pub install_command: String,
}

/// Response for `GET <surface>/targets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetsResponse {
    pub protocol_version: u32,
    pub instances: Vec<ImportTarget>,
    pub installed_dccs: Vec<InstalledDccInfo>,
    pub install_commands: Vec<InstallCommand>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_url: Option<String>,
}

/// A live instance offered on `409 ambiguous_instance`: an instance row
/// with only the animation support of its import contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateInstance {
    pub instance_id: String,
    pub instance_short: String,
    pub dcc_type: String,
    pub display_name: String,
    pub host_version: Option<String>,
    pub adapter_version: Option<String>,
    pub status: String,
    pub import_supported: bool,
    pub unsupported_reason: Option<String>,
    pub upgrade_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accepts_multiple_animations: Option<bool>,
}

impl From<&ImportTarget> for CandidateInstance {
    fn from(target: &ImportTarget) -> Self {
        Self {
            instance_id: target.instance_id.clone(),
            instance_short: target.instance_short.clone(),
            dcc_type: target.dcc_type.clone(),
            display_name: target.display_name.clone(),
            host_version: target.host_version.clone(),
            adapter_version: target.adapter_version.clone(),
            status: target.status.clone(),
            import_supported: target.import_supported,
            unsupported_reason: target.unsupported_reason.clone(),
            upgrade_command: target.upgrade_command.clone(),
            accepts_multiple_animations: target
                .import_contract
                .as_ref()
                .and_then(|contract| contract.accepts_multiple_animations),
        }
    }
}

/// Where the asset of an import comes from.
#[derive(Clone, PartialEq, Eq)]
pub enum AssetSource {
    /// A Meshy CDN URL, downloaded as it is, in the format the request names.
    Url { url: String, format: String },
    /// An import ticket, exchanged for the URL when the job downloads. Meshy
    /// picks the format then, from those the target connector imports.
    Ticket(ImportTicket),
}

impl fmt::Debug for AssetSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url { format, .. } => f
                .debug_struct("Url")
                .field("url", &"[REDACTED]")
                .field("format", format)
                .finish(),
            Self::Ticket(ticket) => fmt::Debug::fmt(ticket, f),
        }
    }
}

/// An import ticket (`mdt_…`). The ticket itself is kept only until the job
/// is done redeeming it (Meshy handed over the file or refused it for good)
/// or ends: every clone shares it, and [`Self::take`] removes it from all of
/// them. Two tickets are equal when their SHA-256 is.
#[derive(Clone)]
pub struct ImportTicket {
    raw: Arc<Mutex<Option<String>>>,
    sha256: [u8; 32],
}

impl ImportTicket {
    #[must_use]
    pub fn new(raw: String) -> Self {
        let sha256 = Sha256::digest(raw.as_bytes()).into();
        Self {
            raw: Arc::new(Mutex::new(Some(raw))),
            sha256,
        }
    }

    /// The ticket, once: every clone has none afterwards.
    #[must_use]
    pub fn take(&self) -> Option<String> {
        self.raw.lock().take()
    }

    /// The ticket, while it is kept, to redeem it (again).
    #[must_use]
    pub fn peek(&self) -> Option<String> {
        self.raw.lock().clone()
    }

    /// The first 8 hex digits of the ticket's SHA-256, the most of it a log
    /// may show.
    #[must_use]
    pub fn short_hash(&self) -> String {
        self.sha256[..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

impl PartialEq for ImportTicket {
    fn eq(&self, other: &Self) -> bool {
        self.sha256 == other.sha256
    }
}

impl Eq for ImportTicket {}

impl fmt::Debug for ImportTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ticket(sha256:{}…)", self.short_hash())
    }
}

/// Validated `POST <surface>/import` request payload.
///
/// The custom [`fmt::Debug`] implementation shows neither the URL nor the ticket.
#[derive(Clone)]
pub struct ValidatedImportRequest {
    pub request_id: String,
    pub dcc_type: String,
    pub instance_id: Option<String>,
    pub source: AssetSource,
    pub name: Option<String>,
    /// Whether a URL's file carries animation. A ticket's file says so when
    /// it is redeemed; this is not used for it.
    pub animation: Option<bool>,
    pub conflict_policy: ConflictPolicy,
    pub auto_launch_confirmed: bool,
    /// Someone at this machine can answer a connector's question during the
    /// import (the management page, a link's confirmation card): the job
    /// then waits for the answer (`needs_action`). A non-interactive job
    /// never waits; it ends instead.
    pub interactive: bool,
}

impl fmt::Debug for ValidatedImportRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedImportRequest")
            .field("request_id", &self.request_id)
            .field("dcc_type", &self.dcc_type)
            .field("instance_id", &self.instance_id)
            .field("source", &self.source)
            .field("name", &self.name)
            .field("animation", &self.animation)
            .field("conflict_policy", &self.conflict_policy)
            .field("auto_launch_confirmed", &self.auto_launch_confirmed)
            .field("interactive", &self.interactive)
            .finish()
    }
}

/// Response for `202 Accepted` on `POST <surface>/import` and `POST <surface>/jobs/{job_id}/resolve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportAcceptedResponse {
    pub job_id: String,
    pub request_id: String,
    pub status: JobStatus,
    pub stage: String,
}

/// Lifecycle state of an asynchronous import job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    NeedsAction,
    Ok,
    Error,
}

/// Response for `GET <surface>/jobs/{job_id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobStatusResponse {
    pub job_id: String,
    pub request_id: String,
    pub status: JobStatus,
    pub stage: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Why the job waits for a Meshy account, while its stage is
    /// `awaiting_account`: `account_not_linked`, `account_reauth_required`
    /// or `account_mismatch`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_issue: Option<String>,
    /// The format the job downloads and imports, once it starts downloading:
    /// the URL's, or the one Meshy chose when the ticket was redeemed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readback: Option<PrivateValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_formats: Option<Vec<String>>,
    /// `no_common_format`: the formats the model can be downloaded in, when
    /// Meshy said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_formats: Option<Vec<String>>,
    /// What the service knows of the job's target and failure, for a
    /// caller that reports them in its own terms. Never serialized.
    #[serde(skip)]
    pub diagnostics: Option<ImportDiagnostics>,
}

/// Raw facts about an import: the target's versions and what went wrong,
/// as the import service saw them. Never serialized: the import routes do
/// not answer with them. The connector's answer may hold scene names and
/// paths, so a caller takes only what it knows to be safe from it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportDiagnostics {
    /// The target's host version, as its instance registered it.
    pub host_version: Option<String>,
    /// The target's connector version, as its instance registered it.
    pub adapter_version: Option<String>,
    /// What the connector's import tool answered a call that did not
    /// import, as it came back.
    pub tool_result: Option<PrivateValue>,
    /// The gateway's error kind of an import call it refused or that broke
    /// (`skill-not-loaded`, `host-died`, ...).
    pub service_error: Option<String>,
    /// The step inside the import service that failed, a fixed name
    /// (`launch_timeout`, `prepare_timeout`, `instance_closed`, ...).
    pub cause: Option<&'static str>,
    /// The HTTP status of a refused download.
    pub http_status: Option<u16>,
}

impl ImportDiagnostics {
    /// The target's versions and nothing else.
    #[must_use]
    pub fn of_target(target: &ImportTarget) -> Self {
        Self {
            host_version: target.host_version.clone(),
            adapter_version: target.adapter_version.clone(),
            ..Self::default()
        }
    }

    /// Whether it holds nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Whether retrying a request that failed with `code` can succeed without the
/// user doing something on this machine first, and cannot import twice.
/// `host_not_running` depends on the host and is set where it is returned.
#[must_use]
pub fn retryable_code(code: &str) -> bool {
    matches!(
        code,
        "instance_not_found"
            | "ambiguous_instance"
            | "unsupported_format"
            | "staged_asset_unavailable"
            | "download_failed"
            | "ticket_expired"
            | "instance_offline"
            | "cancelled"
            | "action_expired"
    )
}

/// Structured error envelope of the import routes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportErrorResponse {
    pub status: &'static str,
    pub code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<CandidateInstance>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_auto_launch: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_project: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_formats: Option<Vec<String>>,
    /// The versions of the instance the request picked, when it picked
    /// one. Never serialized.
    #[serde(skip)]
    pub diagnostics: Option<ImportDiagnostics>,
}

impl ImportErrorResponse {
    /// An error with `code`, retryable as [`retryable_code`] says.
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        Self {
            status: "error",
            retryable: retryable_code(&code),
            code,
            message: message.into(),
            candidates: None,
            can_auto_launch: None,
            per_project: None,
            command: None,
            supported_formats: None,
            diagnostics: None,
        }
    }
}
