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
use crate::gateway::extension::ExtensionContext;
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

    /// Start an installed host that runs without a project. Returns the new
    /// instance's ID when the launch reports one.
    async fn launch_host(&self, dcc_type: &str) -> Result<Option<String>, HostError>;

    /// Load `skill` on the instance `instance_id` of type `dcc_type`.
    async fn load_skill(
        &self,
        instance_id: &str,
        dcc_type: &str,
        skill: &str,
    ) -> Result<(), String>;

    /// Call the backend tool `tool` on exactly the instance `entry`.
    async fn call_tool(
        &self,
        entry: &ServiceEntry,
        tool: &str,
        arguments: Value,
        request_id: &str,
    ) -> Result<Value, HostError>;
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

    /// The host of the gateway that mounts `context`.
    #[must_use]
    pub fn for_extension(context: &ExtensionContext) -> Self {
        Self::new(context.state().clone())
    }

    /// Answer [`ImportHost::installed_hosts`] from `provider`.
    #[must_use]
    pub fn with_installed_hosts(mut self, provider: InstalledHostsProvider) -> Self {
        self.installed = provider;
        self
    }

    fn loaded_slug(&self, instance_id: Uuid, tool: &str) -> Option<String> {
        self.indexed_tools(instance_id)
            .into_iter()
            .find(|row| row.loaded && (row.backend_tool == tool || row.callable_id == tool))
            .map(|row| row.tool_slug)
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
        super::launch::launch_host(self.gateway.registry.registry_dir(), dcc_type)
            .await
            .map_err(|(code, message, retryable)| HostError::new(code, message, retryable))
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
        if let Some(slug) = self.loaded_slug(entry.instance_id, tool) {
            return call_service(&self.gateway, &slug, arguments, None, None, None)
                .await
                .map_err(|err| {
                    HostError::new(err.kind, err.message, err.retryable.unwrap_or(false))
                });
        }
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
        .map_err(|err| HostError::new("backend_call_failed", err, true))
    }
}
