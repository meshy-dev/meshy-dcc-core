//! The narrow interface between the import service and the gateway.
//!
//! [`ImportHost`] is everything the import service needs from the gateway:
//! instance discovery, installed hosts and their launch, and loading a skill
//! and calling a tool on one exact instance. [`GatewayImportHost`] is the
//! gateway's implementation; tests can substitute their own.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

use meshy_dcc_transport::discovery::types::{
    ServiceEntry, ServiceStatus, instance_status_from_entry,
};

use meshy_dcc_gateway_core::policy::GatewayPolicyOperation;
use meshy_dcc_lifecycle::application::instance_launch::{
    HostProcesses, HostRunState, host_run_state,
};

use crate::gateway::backend_client::{
    BackendJsonRpcCallRequest, ops::call_backend_with_structured_error,
};
use crate::gateway::capability::{CapabilityRecord, tool_slug};
use crate::gateway::capability_service::{
    call_budget, call_service, import_backend_timeout, policy_denied_error, safe_discovery_target,
};
use crate::gateway::http_registration::entry_mcp_url;
use crate::gateway::state::GatewayState;
use crate::gateway::tools::tool_load_skill;

use super::catalog::ConnectorCatalog;
use super::installed::{dcc_key, discover_installed_dccs};
use super::types::InstalledDccInfo;

/// A failed launch or tool call, as the import job reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    /// The gateway's error kind of a call it refused or that broke.
    pub service_error: Option<String>,
    /// The step that failed, a fixed name (see
    /// [`super::ImportDiagnostics::cause`]).
    pub cause: Option<&'static str>,
}

impl HostError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable,
            service_error: None,
            cause: None,
        }
    }

    /// The error, caused by the gateway's error `kind`.
    #[must_use]
    pub fn with_service_error(mut self, kind: impl Into<String>) -> Self {
        self.service_error = Some(kind.into());
        self
    }

    /// The error, caused by the step `cause`.
    #[must_use]
    pub fn because(mut self, cause: &'static str) -> Self {
        self.cause = Some(cause);
        self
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

    /// Instances that registered but cannot take calls yet: their hosts are
    /// still starting. They are not among the live ones.
    async fn booting_instances(&self) -> Vec<ServiceEntry> {
        Vec::new()
    }

    /// Status label (`available`, `busy`, ...) of a live instance.
    fn instance_status(&self, entry: &ServiceEntry) -> String;

    /// Whether the gateway's safety policy lets it call this instance.
    fn is_safe_target(&self, entry: &ServiceEntry) -> bool;

    /// The capability-index rows of one instance.
    fn indexed_tools(&self, instance_id: Uuid) -> Vec<IndexedTool>;

    /// Installed DCC adapters, without any filesystem path.
    fn installed_hosts(&self) -> Vec<InstalledDccInfo>;

    /// The connector catalog; the bundled one unless the host has another.
    fn catalog(&self) -> Arc<ConnectorCatalog> {
        ConnectorCatalog::bundled()
    }

    /// Whether `installed`, a host without an instance, is already open.
    async fn run_state(&self, _installed: &InstalledDccInfo) -> HostRunState {
        HostRunState::NotRunning
    }

    /// Start an installed host that runs without a project, through the
    /// standard lifecycle start, and wait until it is ready. Returns the ID
    /// of the instance this start created. A host that is already open is not
    /// started again: `host_restart_required` when it has not loaded its
    /// connector.
    async fn launch_host(&self, dcc_type: &str) -> Result<Option<String>, HostError>;

    /// Load `skill` on the instance `instance_id` of type `dcc_type`.
    async fn load_skill(
        &self,
        instance_id: &str,
        dcc_type: &str,
        skill: &str,
    ) -> Result<(), String>;

    /// Call the backend tool `tool` of `skill` on exactly the instance
    /// `entry`, under the gateway's policy, for at most `budget`. A failed
    /// call's code is `instance_offline` (not sent, may be retried),
    /// `import_failed` (refused before it reached the scene),
    /// `internal_error` or `outcome_unknown`.
    async fn call_tool(
        &self,
        entry: &ServiceEntry,
        skill: &str,
        tool: &str,
        arguments: Value,
        request_id: &str,
        budget: Duration,
    ) -> Result<Value, HostError>;
}

/// The import job code of a failed tool call without a deadline kind:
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
/// kind): `instance_offline` when the instance was not serving and the call
/// can be sent again, `import_failed` when the gateway or the connector
/// refused it before it reached the scene (a missing tool included),
/// `internal_error` when the gateway's safety check refused the target, and
/// `outcome_unknown` otherwise: a call that broke after it was sent
/// (`backend-error`, `host-died`, a timeout) may have changed the scene.
fn service_error_code(kind: &str) -> &'static str {
    match kind {
        "instance-offline" | "not-ready" | "not-applied" | "host-busy" => "instance_offline",
        "not-found"
        | "unknown-slug"
        | "discovery-only-tool"
        | "policy-denied"
        | "unauthorized"
        | "instance-leased"
        | "lease-owner-mismatch"
        | "invalid-params"
        | "bad-request"
        | "skill-not-loaded"
        | "ambiguous"
        | "affinity-violation"
        | "thread-affinity-violation" => "import_failed",
        "unsafe-backend-target" => "internal_error",
        _ => "outcome_unknown",
    }
}

/// Installed-host lookup; replaceable so tests do not read install receipts.
pub type InstalledHostsProvider = Arc<dyn Fn() -> Vec<InstalledDccInfo> + Send + Sync>;

/// [`ImportHost`] backed by a running gateway.
#[derive(Clone)]
pub struct GatewayImportHost {
    gateway: GatewayState,
    /// Replaces this machine's install records.
    installed: Option<InstalledHostsProvider>,
    processes: HostProcesses,
}

impl GatewayImportHost {
    #[must_use]
    pub fn new(gateway: GatewayState) -> Self {
        Self {
            gateway,
            installed: None,
            processes: HostProcesses::system(),
        }
    }

    /// Answer [`ImportHost::installed_hosts`] from `provider`, and use the
    /// bundled catalog: nothing installed or saved on this machine counts.
    #[must_use]
    pub fn with_installed_hosts(mut self, provider: InstalledHostsProvider) -> Self {
        self.installed = Some(provider);
        self
    }

    /// Look for open hosts among `processes` instead of this computer's.
    #[must_use]
    pub fn with_processes(mut self, processes: HostProcesses) -> Self {
        self.processes = processes;
        self
    }
}

#[async_trait::async_trait]
impl ImportHost for GatewayImportHost {
    async fn live_instances(&self) -> Vec<ServiceEntry> {
        self.gateway.live_instances_async().await
    }

    async fn booting_instances(&self) -> Vec<ServiceEntry> {
        let mut entries = self.gateway.all_instances_async().await;
        entries.retain(|entry| {
            entry.status == ServiceStatus::Booting && !entry.is_stale(self.gateway.stale_timeout)
        });
        entries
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
        match &self.installed {
            Some(provider) => provider(),
            None => discover_installed_dccs(self.gateway.registry.registry_dir()),
        }
    }

    fn catalog(&self) -> Arc<ConnectorCatalog> {
        match &self.installed {
            Some(_) => ConnectorCatalog::bundled(),
            None => ConnectorCatalog::current(),
        }
    }

    async fn launch_host(&self, dcc_type: &str) -> Result<Option<String>, HostError> {
        let installed_at = self
            .installed_hosts()
            .into_iter()
            .find(|dcc| dcc_key(&dcc.dcc_type) == dcc_key(dcc_type))
            .and_then(|dcc| dcc.installed_at);
        super::launch::launch_host(
            self.gateway.registry.registry_dir(),
            dcc_type,
            installed_at,
            self.processes.clone(),
        )
        .await
    }

    async fn run_state(&self, installed: &InstalledDccInfo) -> HostRunState {
        host_run_state(
            self.gateway.registry.registry_dir(),
            &installed.dcc_type,
            installed.installed_at,
            &self.processes,
        )
        .await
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
        skill: &str,
        tool: &str,
        arguments: Value,
        request_id: &str,
        budget: Duration,
    ) -> Result<Value, HostError> {
        let started = Instant::now();
        let indexed = self
            .gateway
            .capability_index
            .snapshot()
            .records
            .iter()
            .find(|record| {
                record.instance_id == entry.instance_id
                    && (record.backend_tool == tool || record.callable_id == tool)
            })
            .cloned();
        // An indexed, loaded tool goes through the gateway's call path, with
        // its tool policy and instance lease checks.
        if let Some(record) = indexed.as_ref().filter(|record| record.loaded) {
            let meta = meshy_dcc_jsonrpc::meta_with_timeout_ms(
                None,
                u64::try_from(budget.as_millis()).unwrap_or(u64::MAX),
            );
            return call_service(
                &self.gateway,
                &record.tool_slug,
                arguments,
                meta,
                None,
                None,
            )
            .await
            .map_err(|error| {
                HostError::new(service_error_code(&error.kind), error.message, false)
                    .with_service_error(error.kind)
            });
        }
        // Any other call meets the same policy as an indexed call of `tool`.
        let record = indexed.unwrap_or_else(|| {
            CapabilityRecord::new(
                tool_slug(&entry.dcc_type, &entry.instance_id, tool),
                tool.to_string(),
                tool.to_string(),
                Some(skill.to_string()),
                "",
                Vec::new(),
                entry.dcc_type.clone(),
                entry.instance_id,
                false,
                false,
                None,
            )
        });
        self.gateway
            .policy
            .enforce_record(GatewayPolicyOperation::Call, &record)
            .map_err(|denial| {
                let error = policy_denied_error(denial);
                HostError::new("import_failed", error.message, false).with_service_error(error.kind)
            })?;
        crate::gateway::lease_guard::check_call_owner(entry, None).map_err(|error| {
            HostError::new(
                "import_failed",
                format!("{error}; the instance is in use"),
                false,
            )
            .with_service_error("instance-leased")
        })?;
        let url = entry_mcp_url(entry);
        // The sidecar needs a deadline even while queued. The backend
        // client also deducts the readiness probe before sending the call.
        let (timeout, host_ms) = call_budget(
            budget.min(import_backend_timeout(self.gateway.backend_timeout)),
            None,
            started.elapsed(),
        );
        let params = json!({
            "name": tool,
            "arguments": arguments,
            "_meta": meshy_dcc_jsonrpc::meta_with_timeout_ms(None, host_ms),
        });
        call_backend_with_structured_error(
            &self.gateway.http_client,
            &self.gateway.resilience,
            &url,
            BackendJsonRpcCallRequest {
                method: "tools/call",
                params: Some(params),
                request_id: Some(request_id.to_string()),
                require_ready: true,
                trace_context: None,
                traffic_capture: None,
                timeout,
            },
        )
        .await
        .map_err(|error| {
            match error.body.as_ref().and_then(|body| body["kind"].as_str()) {
                Some(kind @ ("not-applied" | "outcome-unknown")) => {
                    HostError::new(service_error_code(kind), error.message, false)
                        .with_service_error(kind)
                }
                _ => HostError::new(call_error_code(&error.message), error.message, false),
            }
        })
    }
}
