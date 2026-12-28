//! Diagnostic snapshot for `meshy-dcc doctor`.
//!
//! Doctor is the read-only, no-launch view of the control plane: profile
//! selection, local registry inventory, daemon health, and gateway binary
//! discovery state.

pub mod cli_path;

use std::collections::BTreeMap;
use std::path::PathBuf;

use meshy_dcc_gateway_ensure::port_use::inspect_port;
use serde_json::{Value, json};

use crate::application::adapter_import::{self, AdapterImportRequest, probe_adapters};
use crate::application::gateway_profile::{GatewayProfileStore, GatewayTarget};
use crate::application::{gateway_ctrl, gateway_discovery, gateway_ensure, local_registry};
use crate::domain::rest::Endpoint;

#[derive(Debug, Clone)]
pub struct DoctorContext {
    profile_path: PathBuf,
    profile_store: GatewayProfileStore,
    gateway_target: GatewayTarget,
    server_bin: Option<PathBuf>,
    auto_gateway_enabled: bool,
    require_gateway: bool,
    default_gateway_host: String,
    default_gateway_port: u16,
}

impl DoctorContext {
    pub fn new(
        profile_path: PathBuf,
        profile_store: GatewayProfileStore,
        gateway_target: GatewayTarget,
        server_bin: Option<PathBuf>,
        auto_gateway_enabled: bool,
        require_gateway: bool,
        endpoint: &Endpoint,
    ) -> anyhow::Result<Self> {
        let url = reqwest::Url::parse(&endpoint.base_url)?;
        let default_gateway_host = url
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("gateway endpoint has no host"))?
            .to_string();
        let default_gateway_port = url
            .port_or_known_default()
            .ok_or_else(|| anyhow::anyhow!("gateway endpoint has no port"))?;
        Ok(Self {
            profile_path,
            profile_store,
            gateway_target,
            server_bin,
            auto_gateway_enabled,
            require_gateway,
            default_gateway_host,
            default_gateway_port,
        })
    }

    #[must_use]
    pub fn request(
        &self,
        registry_dir: Option<PathBuf>,
        gateway_host: Option<String>,
        gateway_port: Option<u16>,
    ) -> DoctorRequest {
        DoctorRequest {
            profile_path: self.profile_path.clone(),
            profile_store: self.profile_store.clone(),
            gateway_target: self.gateway_target.clone(),
            registry_dir,
            server_bin: self.server_bin.clone(),
            auto_gateway_enabled: self.auto_gateway_enabled,
            require_gateway: self.require_gateway,
            gateway_host: gateway_host.unwrap_or_else(|| self.default_gateway_host.clone()),
            gateway_port: gateway_port.unwrap_or(self.default_gateway_port),
            adapter_python: BTreeMap::new(),
            adapter_catalog: None,
        }
    }

    /// Attach adapter import probe configuration to a request.
    #[must_use]
    pub fn request_with_adapter_probes(
        &self,
        registry_dir: Option<PathBuf>,
        gateway_host: Option<String>,
        gateway_port: Option<u16>,
        adapter_python: BTreeMap<String, PathBuf>,
        adapter_catalog: Option<PathBuf>,
    ) -> DoctorRequest {
        let mut request = self.request(registry_dir, gateway_host, gateway_port);
        request.adapter_python = adapter_python;
        request.adapter_catalog = adapter_catalog;
        request
    }
}

#[derive(Debug, Clone)]
pub struct DoctorRequest {
    pub profile_path: PathBuf,
    pub profile_store: GatewayProfileStore,
    pub gateway_target: GatewayTarget,
    pub registry_dir: Option<PathBuf>,
    pub server_bin: Option<PathBuf>,
    pub auto_gateway_enabled: bool,
    pub require_gateway: bool,
    pub gateway_host: String,
    pub gateway_port: u16,
    /// Explicit `<dcc_type>=<python>` interpreter overrides for adapter probes.
    pub adapter_python: BTreeMap<String, PathBuf>,
    /// Explicit adapter catalog path; `None` uses the bundled release catalog.
    pub adapter_catalog: Option<PathBuf>,
}

pub async fn run_doctor(request: DoctorRequest) -> anyhow::Result<Value> {
    let direct_local = request.gateway_target.is_local() && !request.require_gateway;
    let registry_dir = match request.registry_dir {
        Some(dir) => dir,
        None => gateway_ensure::default_registry_dir()?,
    };
    let pidfile = gateway_ctrl::default_pidfile(&registry_dir);
    let gateway_status = gateway_ctrl::gateway_status(&gateway_ctrl::GatewayCtrlArgs {
        host: request.gateway_host.clone(),
        port: request.gateway_port,
        registry_dir: registry_dir.clone(),
        pidfile,
        start_opts: None,
    })
    .await;
    // Only this computer's programs can be looked up.
    let port_use = match request.gateway_host.as_str() {
        host @ ("127.0.0.1" | "localhost") => Some(inspect_port(host, request.gateway_port).await),
        _ => None,
    };
    let port_problem = port_use
        .as_ref()
        .is_some_and(|found| found.message.is_some());
    let inventory = local_registry::inspect_local_instances(registry_dir.clone());
    let adapter_imports = probe_adapters(&AdapterImportRequest {
        inventory: inventory.as_ref().ok().cloned(),
        python_overrides: request.adapter_python.clone(),
        catalog: request.adapter_catalog.clone(),
    });
    let local_inventory = meshy_dcc_ops::report::local_inventory_json(&registry_dir, &inventory);

    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut snapshot = json!({
        "status": if adapter_import::has_failures(&adapter_imports) || port_problem {
            "degraded"
        } else {
            "ok"
        },
        "cli": {
            "name": crate::application::update::CLI_BINARY_NAME,
            "version": crate::application::update::CLI_VERSION,
        },
        "profile": request.profile_store.summary(
            &request.profile_path,
            Some(&request.gateway_target),
        ),
        "control": {
            "route": if direct_local { "local_mcp_direct" } else { "gateway" },
            "gateway_stats_recorded": !direct_local,
            "stats_hint": if direct_local {
                "Calls with --gateway local bypass the gateway and are not recorded; drop that flag."
            } else {
                "Gateway-routed calls can be attributed with _meta.agent_context.session_id."
            },
        },
        "local": {
            "registry_dir": registry_dir,
            "inventory": local_inventory,
            "transition_registry": meshy_dcc_ops::report::transition_registry_summary(&registry_dir),
        },
        "adapter_imports": adapter_imports,
        "gateway": {
            "auto_start_enabled": request.auto_gateway_enabled,
            "default_base_url": format!(
                "http://{}:{}",
                request.gateway_host,
                request.gateway_port,
            ),
            "status": gateway_status,
            "port_use": port_use,
        },
        "server_binary": gateway_discovery::diagnose_gateway_bin(request.server_bin.as_ref()),
    });
    // systemd is the only service manager here that can say how it is doing.
    #[cfg(target_os = "linux")]
    {
        let service = crate::application::service::service_status().await?["service"].take();
        if matches!(service["state"].as_str(), Some("failed" | "not_loaded")) {
            snapshot["status"] = json!("degraded");
        }
        snapshot["gateway"]["service"] = service;
    }
    Ok(snapshot)
}
