//! Request and response types of the import routes.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use meshy_dcc_cloud::import_params::ConflictPolicy;

/// Version of the import routes' request and response shapes.
pub const IMPORT_PROTOCOL_VERSION: u32 = 1;

/// Default maximum asset file size in megabytes (1 GiB).
pub const DEFAULT_MAX_FILE_SIZE_MB: u64 = 1024;

/// How an import target is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetTransport {
    /// A DCC instance connected to this gateway through its adapter.
    CoreAdapter,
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
    /// Optional staging strategy advertised by the adapter.
    pub staging: Option<String>,
}

impl Default for TargetExecutionMeta {
    fn default() -> Self {
        Self {
            skill: "meshy-import".to_string(),
            tool: "meshy_import__import_asset".to_string(),
            staging: None,
        }
    }
}

/// Live import target returned by `GET <surface>/targets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportTarget {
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

/// Response for `GET <surface>/targets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetsResponse {
    pub protocol_version: u32,
    pub instances: Vec<ImportTarget>,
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

impl From<&ImportTarget> for CandidateInstance {
    fn from(target: &ImportTarget) -> Self {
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
    pub frame_rate: Option<f64>,
    pub sim_ready: Option<Value>,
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

/// Payload for `POST <surface>/jobs/{job_id}/resolve`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveJobRequest {
    pub conflict_policy: String,
}

/// Structured error envelope of the import routes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportErrorResponse {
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

impl ImportErrorResponse {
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
