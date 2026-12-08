//! Request and response types of the import routes.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use meshy_dcc_cloud::import_params::ConflictPolicy;

/// Version of the import routes' request and response shapes.
pub const IMPORT_PROTOCOL_VERSION: u32 = 2;

/// Default and largest asset file size in megabytes (1 GiB).
pub const DEFAULT_MAX_FILE_SIZE_MB: u64 = meshy_dcc_cloud::import_params::MAX_IMPORT_FILE_SIZE_MB;

/// What a connector declared it can import (`capabilities.scene_import`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportContract {
    /// Formats in the connector's order of preference.
    pub formats: Vec<String>,
    pub accepts_animation: bool,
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
    /// Registered moments ago and has not declared yet: its first heartbeat
    /// may still bring the declaration.
    #[serde(skip)]
    pub awaiting_declaration: bool,
    #[serde(skip)]
    pub reason: Option<UnsupportedReason>,
}

/// Summary of an installed DCC adapter (strictly free of local filesystem paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledDccInfo {
    pub dcc_type: String,
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_version: Option<String>,
    pub per_project: bool,
    pub can_auto_launch: bool,
    pub installed: bool,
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
/// without its import contract.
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
        }
    }
}

/// Validated `POST <surface>/import` request payload.
#[derive(Debug, Clone)]
pub struct ValidatedImportRequest {
    pub request_id: String,
    pub dcc_type: String,
    pub instance_id: Option<String>,
    pub url: String,
    pub format: String,
    pub name: Option<String>,
    pub animation: Option<bool>,
    pub conflict_policy: ConflictPolicy,
    pub auto_launch_confirmed: bool,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readback: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_formats: Option<Vec<String>>,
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
        }
    }
}
