//! Request and response contracts for the `/webapp/v1/*` gateway surface.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Frozen protocol version for `/webapp/v1/*`.
pub const WEBAPP_PROTOCOL_VERSION: u32 = 1;

/// Default gateway port used to detect port-conflict fallback.
pub const DEFAULT_GATEWAY_PORT: u16 = 19765;

/// Default maximum asset file size in megabytes (1 GiB).
pub const DEFAULT_MAX_FILE_SIZE_MB: u64 = 1024;

/// How the gateway service is currently running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceMode {
    Daemon,
    Ephemeral,
}

/// Transport backing a discovered webapp import target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetTransport {
    CoreAdapter,
    LegacyPlugin,
}

/// Conflict resolution policy when a host already has an open project/scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    Ask,
    CloseAndNew,
    ImportResource,
}

impl ConflictPolicy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::CloseAndNew => "close_and_new",
            Self::ImportResource => "import_resource",
        }
    }

    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "close_and_new" => Some(Self::CloseAndNew),
            "import_resource" => Some(Self::ImportResource),
            _ => None,
        }
    }
}

/// Response for `GET /webapp/v1/status`.
///
/// Intentionally omits filesystem paths, OS usernames, and telemetry install IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResponse {
    pub protocol_version: u32,
    pub core_version: String,
    pub service_mode: ServiceMode,
    pub legacy_bridge_compat: bool,
    pub port_conflict_fallback: bool,
    /// Whether `/webapp/v1/import` accepts imports; off by default.
    pub import_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_url: Option<String>,
}

/// Capabilities advertised by an import target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportContract {
    pub formats: Vec<String>,
    pub accepts_animation: bool,
    pub max_file_size_mb: u64,
    pub readback_guaranteed: bool,
    pub supports_project_open_options: bool,
}

impl Default for ImportContract {
    fn default() -> Self {
        Self {
            formats: vec!["glb".to_string(), "fbx".to_string(), "obj".to_string()],
            accepts_animation: false,
            max_file_size_mb: DEFAULT_MAX_FILE_SIZE_MB,
            readback_guaranteed: true,
            supports_project_open_options: false,
        }
    }
}

/// Internal adapter invocation hints derived from adapter metadata (never serialized).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetExecutionMeta {
    /// Skill name to load before invoking the import tool (default: `"meshy-import"`).
    pub skill: String,
    /// Backend tool name (default: `"meshy_import__import_asset"`).
    pub tool: String,
    /// Optional legacy plugin loopback port (only for `TargetTransport::LegacyPlugin`).
    pub legacy_port: Option<u16>,
    /// Optional staging strategy advertised by the adapter.
    pub staging: Option<String>,
}

impl Default for TargetExecutionMeta {
    fn default() -> Self {
        Self {
            skill: "meshy-import".to_string(),
            tool: "meshy_import__import_asset".to_string(),
            legacy_port: None,
            staging: None,
        }
    }
}

/// Live import target returned by `GET /webapp/v1/targets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebappTarget {
    pub instance_id: String,
    pub instance_short: String,
    pub dcc_type: String,
    pub display_name: String,
    pub host_version: Option<String>,
    pub adapter_version: Option<String>,
    pub status: String,
    pub transport: TargetTransport,
    pub import_contract: ImportContract,
    #[serde(skip)]
    pub execution_meta: TargetExecutionMeta,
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

/// Response for `GET /webapp/v1/targets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetsResponse {
    pub protocol_version: u32,
    pub instances: Vec<WebappTarget>,
    pub installed_dccs: Vec<InstalledDccInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_url: Option<String>,
}

/// Disambiguation candidate returned on `409 ambiguous_instance`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateInstance {
    pub instance_id: String,
    pub instance_short: String,
    pub dcc_type: String,
    pub display_name: String,
    pub host_version: Option<String>,
    pub transport: TargetTransport,
}

impl From<&WebappTarget> for CandidateInstance {
    fn from(target: &WebappTarget) -> Self {
        Self {
            instance_id: target.instance_id.clone(),
            instance_short: target.instance_short.clone(),
            dcc_type: target.dcc_type.clone(),
            display_name: target.display_name.clone(),
            host_version: target.host_version.clone(),
            transport: target.transport,
        }
    }
}

/// Validated `POST /webapp/v1/import` request payload.
#[derive(Debug, Clone)]
pub struct ValidatedImportRequest {
    pub request_id: String,
    pub dcc_type: String,
    pub instance_id: Option<String>,
    pub url: String,
    pub format: String,
    pub name: Option<String>,
    pub animation: Option<bool>,
    pub frame_rate: Option<f64>,
    pub sim_ready: Option<Value>,
    pub conflict_policy: ConflictPolicy,
    pub auto_launch_confirmed: bool,
}

/// Response for `202 Accepted` on `POST /webapp/v1/import` and `POST /webapp/v1/jobs/{job_id}/resolve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportAcceptedResponse {
    pub job_id: String,
    pub request_id: String,
    pub status: JobStatus,
    pub stage: String,
}

/// Lifecycle state of an asynchronous webapp import job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    NeedsAction,
    Ok,
    Error,
}

/// Response for `GET /webapp/v1/jobs/{job_id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobStatusResponse {
    pub job_id: String,
    pub request_id: String,
    pub status: JobStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readback: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

/// Payload for `POST /webapp/v1/jobs/{job_id}/resolve`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveJobRequest {
    pub conflict_policy: String,
}

/// Structured error envelope for `/webapp/v1/*`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebappErrorResponse {
    pub status: &'static str,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<CandidateInstance>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_auto_launch: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_project: Option<bool>,
}

impl WebappErrorResponse {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: "error",
            code: code.into(),
            message: message.into(),
            candidates: None,
            can_auto_launch: None,
            per_project: None,
        }
    }
}
