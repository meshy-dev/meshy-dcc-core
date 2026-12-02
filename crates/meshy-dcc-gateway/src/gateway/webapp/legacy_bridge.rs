//! Opt-in pluggable compatibility bridge for legacy localhost Send To plugins.
//!
//! Controlled by `MESHY_DCC_LEGACY_BRIDGE_COMPAT` (default `false`; `1`/`true`
//! enables). Completely isolated from `/mcp` and `FileRegistry`:
//! - Never binds ports 5324–5332.
//! - Passively probes localhost 5324–5332 with a 400 ms timeout + short TTL cache
//!   ONLY for DCC types that do not have a connected native Core adapter.
//! - Forwards validated Meshy CDN URLs to `POST http://127.0.0.1:<port>/import`
//!   with `{ url, format, frameRate, name, simReady? }`, normalizing both
//!   `body.message` and ZBrush's `body.error`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use parking_lot::RwLock;
use serde_json::{Map, Value, json};

use super::core_adapter::normalize_dcc;
use super::traits::{ImportExecutionOutcome, ImportExecutionRequest, ImportExecutor, TargetSource};
use super::types::{
    DEFAULT_MAX_FILE_SIZE_MB, ImportContract, TargetExecutionMeta, TargetTransport, WebappTarget,
};

/// Environment variable toggling opt-in legacy bridge discovery & forwarding.
pub const LEGACY_BRIDGE_COMPAT_ENV: &str = "MESHY_DCC_LEGACY_BRIDGE_COMPAT";

/// Per-port passive probe timeout (400 ms).
const PROBE_TIMEOUT: Duration = Duration::from_millis(400);

/// Short cache TTL for passive probe results.
const PROBE_CACHE_TTL: Duration = Duration::from_secs(5);

/// Import forwarding timeout for legacy plugins.
const LEGACY_IMPORT_TIMEOUT: Duration = Duration::from_secs(120);

/// Specification for one legacy localhost plugin slot.
#[derive(Debug, Clone)]
pub struct LegacyPluginSlot {
    pub dcc_type: String,
    pub display_name: String,
    pub port: u16,
    pub formats: Vec<String>,
    pub accepts_animation: bool,
}

/// Default legacy localhost plugin port table (5324–5332).
#[must_use]
pub fn default_legacy_slots() -> Vec<LegacyPluginSlot> {
    vec![
        LegacyPluginSlot {
            dcc_type: "blender".into(),
            display_name: "Blender (Legacy Plugin)".into(),
            port: 5324,
            formats: vec!["glb".into(), "fbx".into(), "obj".into()],
            accepts_animation: true,
        },
        LegacyPluginSlot {
            dcc_type: "godot".into(),
            display_name: "Godot (Legacy Plugin)".into(),
            port: 5325,
            formats: vec!["glb".into()],
            accepts_animation: true,
        },
        LegacyPluginSlot {
            dcc_type: "unity".into(),
            display_name: "Unity (Legacy Plugin)".into(),
            port: 5326,
            formats: vec!["fbx".into(), "obj".into(), "glb".into()],
            accepts_animation: true,
        },
        LegacyPluginSlot {
            dcc_type: "unreal".into(),
            display_name: "Unreal Engine (Legacy Plugin)".into(),
            port: 5327,
            formats: vec!["glb".into(), "fbx".into()],
            accepts_animation: true,
        },
        LegacyPluginSlot {
            dcc_type: "maya".into(),
            display_name: "Maya (Legacy Plugin)".into(),
            port: 5328,
            formats: vec!["fbx".into(), "obj".into()],
            accepts_animation: true,
        },
        LegacyPluginSlot {
            dcc_type: "3dsmax".into(),
            display_name: "3ds Max (Legacy Plugin)".into(),
            port: 5329,
            formats: vec!["fbx".into(), "obj".into()],
            accepts_animation: true,
        },
        LegacyPluginSlot {
            dcc_type: "omniverse".into(),
            display_name: "Omniverse (Legacy Plugin)".into(),
            port: 5331,
            formats: vec!["usdz".into(), "usd".into(), "glb".into()],
            accepts_animation: false,
        },
        LegacyPluginSlot {
            dcc_type: "zbrush".into(),
            display_name: "ZBrush (Legacy Plugin)".into(),
            port: 5332,
            formats: vec!["obj".into(), "fbx".into()],
            accepts_animation: false,
        },
    ]
}

#[derive(Debug, Clone)]
struct CachedProbe {
    alive: bool,
    host_version: Option<String>,
    display_name: Option<String>,
    checked_at: Instant,
}

/// Pluggable opt-in legacy localhost plugin bridge.
#[derive(Clone)]
pub struct LegacyBridgeExecutor {
    enabled: bool,
    slots: Arc<Vec<LegacyPluginSlot>>,
    probe_client: reqwest::Client,
    import_client: reqwest::Client,
    cache: Arc<RwLock<HashMap<(String, u16), CachedProbe>>>,
    cache_ttl: Duration,
}

impl LegacyBridgeExecutor {
    /// Construct from `MESHY_DCC_LEGACY_BRIDGE_COMPAT` (default disabled).
    #[must_use]
    pub fn from_env() -> Self {
        let enabled = legacy_bridge_enabled_from_env();
        Self::new(enabled, default_legacy_slots())
    }

    /// Construct with explicit enable flag and port slots (also used by tests).
    #[must_use]
    pub fn new(enabled: bool, slots: Vec<LegacyPluginSlot>) -> Self {
        let probe_client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(PROBE_TIMEOUT)
            .timeout(PROBE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let import_client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(LEGACY_IMPORT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            enabled,
            slots: Arc::new(slots),
            probe_client,
            import_client,
            cache: Arc::new(RwLock::new(HashMap::new())),
            cache_ttl: PROBE_CACHE_TTL,
        }
    }

    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    async fn probe_slot(&self, slot: &LegacyPluginSlot) -> Option<WebappTarget> {
        let key = (normalize_dcc(&slot.dcc_type), slot.port);
        if let Some(cached) = self.cache.read().get(&key).cloned()
            && cached.checked_at.elapsed() < self.cache_ttl
        {
            return cached
                .alive
                .then(|| slot_to_target(slot, cached.host_version, cached.display_name));
        }

        let probe_result = probe_localhost_plugin(&self.probe_client, slot.port).await;
        let cached = CachedProbe {
            alive: probe_result.is_some(),
            host_version: probe_result
                .as_ref()
                .and_then(|info| info.host_version.clone()),
            display_name: probe_result
                .as_ref()
                .and_then(|info| info.display_name.clone()),
            checked_at: Instant::now(),
        };
        self.cache.write().insert(key, cached.clone());

        cached
            .alive
            .then(|| slot_to_target(slot, cached.host_version, cached.display_name))
    }
}

#[derive(Debug, Default)]
struct ProbeInfo {
    host_version: Option<String>,
    display_name: Option<String>,
}

async fn probe_localhost_plugin(client: &reqwest::Client, port: u16) -> Option<ProbeInfo> {
    tokio::time::timeout(PROBE_TIMEOUT, async {
        for path in ["/ping", "/status", "/"] {
            let url = format!("http://127.0.0.1:{port}{path}");
            let Ok(resp) = client.get(&url).send().await else {
                // Connection refused or timeout: port is not serving HTTP.
                return None;
            };
            if resp.status().is_success() {
                let mut info = ProbeInfo::default();
                if let Ok(body) = resp.json::<Value>().await {
                    info.host_version = body
                        .get("version")
                        .or_else(|| body.get("host_version"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    info.display_name = body
                        .get("name")
                        .or_else(|| body.get("display_name"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                return Some(info);
            }
            // 404/405 means an HTTP server is alive on this port, try the next probe path.
            if resp.status().as_u16() != 404 && resp.status().as_u16() != 405 {
                return None;
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

fn slot_to_target(
    slot: &LegacyPluginSlot,
    host_version: Option<String>,
    display_name: Option<String>,
) -> WebappTarget {
    let dcc = normalize_dcc(&slot.dcc_type);
    WebappTarget {
        instance_id: format!("legacy-{dcc}-{}", slot.port),
        instance_short: format!("leg-{}", slot.port),
        dcc_type: dcc,
        display_name: display_name.unwrap_or_else(|| slot.display_name.clone()),
        host_version,
        adapter_version: None,
        status: "available".to_string(),
        transport: TargetTransport::LegacyPlugin,
        import_contract: ImportContract {
            formats: slot.formats.clone(),
            accepts_animation: slot.accepts_animation,
            max_file_size_mb: DEFAULT_MAX_FILE_SIZE_MB,
            readback_guaranteed: false,
            supports_project_open_options: false,
        },
        execution_meta: TargetExecutionMeta {
            skill: String::new(),
            tool: String::new(),
            legacy_port: Some(slot.port),
            staging: None,
        },
    }
}

#[async_trait::async_trait]
impl TargetSource for LegacyBridgeExecutor {
    fn transport(&self) -> TargetTransport {
        TargetTransport::LegacyPlugin
    }

    async fn discover_targets(&self, exclude_dccs: &HashSet<String>) -> Vec<WebappTarget> {
        if !self.enabled {
            return Vec::new();
        }
        let futs = self
            .slots
            .iter()
            .filter(|slot| !exclude_dccs.contains(&normalize_dcc(&slot.dcc_type)))
            .map(|slot| self.probe_slot(slot));
        let mut discovered: Vec<WebappTarget> =
            join_all(futs).await.into_iter().flatten().collect();
        discovered.sort_by(|a, b| a.dcc_type.cmp(&b.dcc_type));
        discovered
    }
}

#[async_trait::async_trait]
impl ImportExecutor for LegacyBridgeExecutor {
    fn transport(&self) -> TargetTransport {
        TargetTransport::LegacyPlugin
    }

    async fn execute_import(
        &self,
        target: &WebappTarget,
        request: &ImportExecutionRequest,
    ) -> ImportExecutionOutcome {
        if !self.enabled {
            return ImportExecutionOutcome::Error {
                code: "legacy_bridge_disabled".to_string(),
                message: "legacy bridge compatibility is disabled".to_string(),
                details: None,
                retryable: false,
            };
        }

        let Some(port) = target.execution_meta.legacy_port else {
            return ImportExecutionOutcome::Error {
                code: "legacy_port_missing".to_string(),
                message: format!("no legacy port recorded for {}", target.instance_id),
                details: None,
                retryable: false,
            };
        };

        let mut body = Map::new();
        body.insert("url".to_string(), Value::String(request.url.clone()));
        body.insert("format".to_string(), Value::String(request.format.clone()));
        body.insert(
            "frameRate".to_string(),
            json!(request.frame_rate.unwrap_or(30.0)),
        );
        body.insert(
            "name".to_string(),
            Value::String(
                request
                    .name
                    .clone()
                    .unwrap_or_else(|| "Meshy_Asset".to_string()),
            ),
        );
        if let Some(ref sim_ready) = request.sim_ready {
            body.insert("simReady".to_string(), sim_ready.clone());
        }

        let endpoint = format!("http://127.0.0.1:{port}/import");
        let resp = match self.import_client.post(&endpoint).json(&body).send().await {
            Ok(resp) => resp,
            Err(err) => {
                return ImportExecutionOutcome::Error {
                    code: "legacy_plugin_unreachable".to_string(),
                    message: format!("legacy plugin on port {port} failed: {err}"),
                    details: None,
                    retryable: true,
                };
            }
        };

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        normalize_legacy_response(status, &text)
    }
}

/// Normalize legacy plugin HTTP responses, including `body.message` and ZBrush's `body.error`.
pub(crate) fn normalize_legacy_response(
    status: reqwest::StatusCode,
    raw_body: &str,
) -> ImportExecutionOutcome {
    let parsed_json = serde_json::from_str::<Value>(raw_body).ok();

    if let Some(ref body) = parsed_json {
        // ZBrush (and several legacy plugins) report failures in `body.error`, even with HTTP 200.
        if let Some(err_val) = body.get("error") {
            let err_msg = match err_val {
                Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                Value::Object(obj) => obj
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| Some(err_val.to_string())),
                Value::Bool(true) => body
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| Some("legacy plugin reported an error".to_string())),
                _ => None,
            };
            if let Some(message) = err_msg {
                return ImportExecutionOutcome::Error {
                    code: "legacy_import_failed".to_string(),
                    message,
                    details: Some(body.clone()),
                    retryable: false,
                };
            }
        }

        let explicit_error = body.get("status").and_then(Value::as_str) == Some("error")
            || body.get("ok").and_then(Value::as_bool) == Some(false)
            || body.get("success").and_then(Value::as_bool) == Some(false);

        if !status.is_success() || explicit_error {
            let message = body
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("legacy plugin returned HTTP {status}"));
            return ImportExecutionOutcome::Error {
                code: "legacy_import_failed".to_string(),
                message,
                details: Some(body.clone()),
                retryable: status.is_server_error(),
            };
        }

        let message = body
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string);
        return ImportExecutionOutcome::Ok {
            readback: None,
            message,
        };
    }

    if status.is_success() {
        let message = (!raw_body.trim().is_empty()).then(|| raw_body.trim().to_string());
        ImportExecutionOutcome::Ok {
            readback: None,
            message,
        }
    } else {
        let message = if raw_body.trim().is_empty() {
            format!("legacy plugin returned HTTP {status}")
        } else {
            raw_body.trim().to_string()
        };
        ImportExecutionOutcome::Error {
            code: "legacy_import_failed".to_string(),
            message,
            details: None,
            retryable: status.is_server_error(),
        }
    }
}

#[must_use]
pub fn legacy_bridge_enabled_from_env() -> bool {
    std::env::var(LEGACY_BRIDGE_COMPAT_ENV)
        .ok()
        .is_some_and(|val| {
            matches!(
                val.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}
