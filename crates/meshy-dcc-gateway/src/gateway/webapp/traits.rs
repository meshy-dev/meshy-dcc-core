//! Narrow trait abstractions separating target discovery and import execution.

use std::collections::HashSet;
use std::path::PathBuf;

use serde_json::Value;

use super::types::{ConflictPolicy, TargetTransport, WebappTarget};

/// Asset staged locally on disk by `AssetFetcher` with its verified SHA-256 digest.
#[derive(Debug, Clone)]
pub struct StagedAsset {
    /// Directory containing the staged asset and `handoff-receipt.json`.
    pub staging_dir: PathBuf,
    /// Primary model file path passed to the adapter's import tool.
    pub primary_file: PathBuf,
    /// Optional directory containing extracted textures.
    pub texture_dir: Option<PathBuf>,
    /// Verified lowercase hex SHA-256 of the downloaded payload.
    pub sha256: String,
    /// Normalized format string (e.g. `"glb"`, `"fbx"`, `"obj"`).
    pub format: String,
    /// Total downloaded bytes.
    pub bytes: u64,
    /// Path to the written `handoff-receipt.json`.
    pub receipt_path: PathBuf,
}

/// Concrete import request dispatched to an [`ImportExecutor`].
#[derive(Debug, Clone)]
pub struct ImportExecutionRequest {
    pub request_id: String,
    pub dcc_type: String,
    pub url: String,
    pub format: String,
    pub name: Option<String>,
    pub animation: Option<bool>,
    pub frame_rate: Option<f64>,
    pub sim_ready: Option<Value>,
    pub conflict_policy: ConflictPolicy,
    /// Present for `CoreAdapter` executions (populated by `AssetFetcher` and
    /// reused across `/resolve` calls without re-downloading).
    pub staged_asset: Option<StagedAsset>,
}

/// Normalized outcome returned by an [`ImportExecutor`].
#[derive(Debug, Clone)]
pub enum ImportExecutionOutcome {
    Ok {
        readback: Option<Value>,
        message: Option<String>,
    },
    NeedsAction {
        code: String,
        message: String,
        details: Value,
    },
    Error {
        code: String,
        message: String,
        details: Option<Value>,
        retryable: bool,
    },
}

/// Source of live import targets (native Core adapters or opt-in legacy bridge).
#[async_trait::async_trait]
pub trait TargetSource: Send + Sync {
    /// Transport family produced by this source.
    fn transport(&self) -> TargetTransport;

    /// Discover currently reachable import targets.
    ///
    /// `exclude_dccs` contains normalized lowercase DCC types already served by
    /// a higher-priority source (e.g. connected native Core adapters).
    async fn discover_targets(&self, exclude_dccs: &HashSet<String>) -> Vec<WebappTarget>;
}

/// Executor that performs an import against one resolved [`WebappTarget`].
#[async_trait::async_trait]
pub trait ImportExecutor: Send + Sync {
    /// Transport family handled by this executor.
    fn transport(&self) -> TargetTransport;

    /// Run the import operation against `target`.
    async fn execute_import(
        &self,
        target: &WebappTarget,
        request: &ImportExecutionRequest,
    ) -> ImportExecutionOutcome;
}
