//! The narrow interface between the import service and the gateway.
//!
//! [`ImportHost`] is everything the import service needs from the gateway:
//! instance discovery, installed hosts and their launch, and loading a skill
//! and calling a tool on one exact instance. [`GatewayImportHost`] is the
//! gateway's implementation; tests can substitute their own.

use std::sync::Arc;

use serde_json::{Value, json};
use uuid::Uuid;

use meshy_dcc_transport::discovery::types::{ServiceEntry, instance_status_from_entry};

use crate::gateway::backend_client::call_backend;
use crate::gateway::capability_service::{call_service, safe_discovery_target};
use crate::gateway::http_registration::entry_mcp_url;
use crate::gateway::state::GatewayState;
use crate::gateway::tools::tool_load_skill;

use super::installed::discover_installed_dccs;
use super::types::InstalledDccInfo;

/// A failed launch or tool call, as the import job reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl HostError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable,
        }
    }
}

/// One capability-index row of an instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedTool {
    pub tool_slug: String,
    pub backend_tool: String,
    pub callable_id: String,
    pub skill_name: Option<String>,
    /// Whether the tool's skill is loaded on the instance.
    pub loaded: bool,
}

/// Everything the import service needs from the gateway.
#[async_trait::async_trait]
pub trait ImportHost: Send + Sync {
    /// Instances currently connected to the gateway.
    async fn live_instances(&self) -> Vec<ServiceEntry>;

    /// Status label (`available`, `busy`, ...) of a live instance.
    fn instance_status(&self, entry: &ServiceEntry) -> String;

    /// Whether the gateway's safety policy lets it call this instance.
    fn is_safe_target(&self, entry: &ServiceEntry) -> bool;

    /// The capability-index rows of one instance.
    fn indexed_tools(&self, instance_id: Uuid) -> Vec<IndexedTool>;

    /// Installed DCC adapters, without any filesystem path.
    fn installed_hosts(&self) -> Vec<InstalledDccInfo>;

    /// Start an installed host that runs without a project, through the
    /// standard lifecycle start, and wait until it is ready. Returns the ID
    /// of the instance this start created.
    async fn launch_host(&self, dcc_type: &str) -> Result<Option<String>, HostError>;

    /// Load `skill` on the instance `instance_id` of type `dcc_type`.
    async fn load_skill(
        &self,
        instance_id: &str,
        dcc_type: &str,
        skill: &str,
    ) -> Result<(), String>;

    /// Call the backend tool `tool` on exactly the instance `entry`. A failed
    /// call's code is `instance_offline` (not sent), `import_failed` (the
    /// connector refused it) or `outcome_unknown`.
    async fn call_tool(
        &self,
        entry: &ServiceEntry,
        tool: &str,
        arguments: Value,
        request_id: &str,
    ) -> Result<Value, HostError>;
}

/// The import job code of a failed tool call (`call_backend`'s message):
/// `instance_offline` when the call was not sent because the instance is not
/// serving, `import_failed` when the connector answered with an error, and
/// `outcome_unknown` otherwise: the call may have reached the scene.
fn call_error_code(message: &str) -> &'static str {
    if message.contains(": backend not ready")
        || message.contains(": not a Meshy DCC HTTP endpoint")
    {
        "instance_offline"
    } else if message.contains(": backend error ") {
        "import_failed"
    } else {
        "outcome_unknown"
    }
}

/// The import job code of a failed indexed call (`call_service`'s error
/// kind): `instance_offline` when the call was not sent to a serving
/// instance, `import_failed` when the gateway or the host refused it, and
/// `outcome_unknown` otherwise.
fn service_error_code(kind: &str) -> &'static str {
    match kind {
        "instance-offline" | "not-ready" | "not-applied" | "host-busy" | "not-found"
        | "unknown-slug" => "instance_offline",
        "policy-denied"
        | "unauthorized"
        | "instance-leased"
        | "lease-owner-mismatch"
        | "invalid-params"
        | "bad-request"
        | "skill-not-loaded"
        | "ambiguous"
        | "affinity-violation"
        | "thread-affinity-violation"
        | "backend-error" => "import_failed",
        _ => "outcome_unknown",
    }
}

/// Installed-host lookup; replaceable so tests do not read install receipts.
pub type InstalledHostsProvider = Arc<dyn Fn() -> Vec<InstalledDccInfo> + Send + Sync>;

/// [`ImportHost`] backed by a running gateway.
#[derive(Clone)]
pub struct GatewayImportHost {
    gateway: GatewayState,
    installed: InstalledHostsProvider,
}

impl GatewayImportHost {
    #[must_use]
    pub fn new(gateway: GatewayState) -> Self {
        let registry_dir = gateway.registry.registry_dir().to_path_buf();
        let installed: InstalledHostsProvider =
            Arc::new(move || discover_installed_dccs(&registry_dir));
        Self { gateway, installed }
    }

    /// Answer [`ImportHost::installed_hosts`] from `provider`.
    #[must_use]
    pub fn with_installed_hosts(mut self, provider: InstalledHostsProvider) -> Self {
        self.installed = provider;
        self
    }
}

#[async_trait::async_trait]
impl ImportHost for GatewayImportHost {
    async fn live_instances(&self) -> Vec<ServiceEntry> {
        self.gateway.live_instances_async().await
    }

    fn instance_status(&self, entry: &ServiceEntry) -> String {
        let status = instance_status_from_entry(entry, entry.is_stale(self.gateway.stale_timeout));
        serde_json::to_value(status.status)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "available".to_string())
    }

    fn is_safe_target(&self, entry: &ServiceEntry) -> bool {
        safe_discovery_target(entry)
    }

    fn indexed_tools(&self, instance_id: Uuid) -> Vec<IndexedTool> {
        self.gateway
            .capability_index
            .snapshot()
            .records
            .iter()
            .filter(|record| record.instance_id == instance_id)
            .map(|record| IndexedTool {
                tool_slug: record.tool_slug.clone(),
                backend_tool: record.backend_tool.clone(),
                callable_id: record.callable_id.clone(),
                skill_name: record.skill_name.clone(),
                loaded: record.loaded,
            })
            .collect()
    }

    fn installed_hosts(&self) -> Vec<InstalledDccInfo> {
        (self.installed)()
    }

    async fn launch_host(&self, dcc_type: &str) -> Result<Option<String>, HostError> {
        super::launch::launch_host(self.gateway.registry.registry_dir(), dcc_type).await
    }

    async fn load_skill(
        &self,
        instance_id: &str,
        dcc_type: &str,
        skill: &str,
    ) -> Result<(), String> {
        let args = json!({
            "skill_name": skill,
            "instance_id": instance_id,
            "dcc": dcc_type,
        });
        let (text, is_error) = tool_load_skill(&self.gateway, &args).await;
        if is_error { Err(text) } else { Ok(()) }
    }

    async fn call_tool(
        &self,
        entry: &ServiceEntry,
        tool: &str,
        arguments: Value,
        request_id: &str,
    ) -> Result<Value, HostError> {
        // An indexed, loaded tool goes through the gateway's call path, with
        // its tool policy and instance lease checks.
        let indexed = self
            .indexed_tools(entry.instance_id)
            .into_iter()
            .find(|row| row.loaded && (row.backend_tool == tool || row.callable_id == tool));
        if let Some(row) = indexed {
            return call_service(&self.gateway, &row.tool_slug, arguments, None, None, None)
                .await
                .map_err(|error| {
                    HostError::new(service_error_code(&error.kind), error.message, false)
                });
        }
        crate::gateway::lease_guard::check_call_owner(entry, None).map_err(|error| {
            HostError::new(
                "import_failed",
                format!("{error}; the instance is in use"),
                false,
            )
        })?;
        let url = entry_mcp_url(entry);
        let params = json!({
            "name": tool,
            "arguments": arguments,
        });
        call_backend(
            &self.gateway.http_client,
            &self.gateway.resilience,
            &url,
            "tools/call",
            Some(params),
            Some(request_id.to_string()),
            self.gateway.backend_timeout,
        )
        .await
        .map_err(|error| HostError::new(call_error_code(&error), error, false))
    }
}
