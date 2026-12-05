//! Native Core adapter [`TargetSource`] and [`ImportExecutor`].
//!
//! Reads live instances from [`GatewayState`], inspects adapter-advertised
//! `capabilities.meshy_import` metadata (falling back cleanly to discovering
//! `meshy_import__import_asset` in the capability index), ensures the
//! `meshy-import` skill is loaded, and dispatches the import with structured
//! `needs_action` and `readback` parsing.
//!
//! Contains zero per-host routing branches: all host capabilities come from
//! adapter-advertised metadata or catalog declarations.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use meshy_dcc_gateway_core::capability_naming::instance_short;
use meshy_dcc_transport::discovery::types::{ServiceEntry, instance_status_from_entry};

use crate::gateway::backend_client::call_backend;
use crate::gateway::capability_service::{call_service, safe_discovery_target};
use crate::gateway::http_registration::entry_mcp_url;
use crate::gateway::state::GatewayState;
use crate::gateway::tools::tool_load_skill;

use super::traits::{ImportExecutionOutcome, ImportExecutionRequest, ImportExecutor, TargetSource};
use super::types::{
    DEFAULT_MAX_FILE_SIZE_MB, ImportContract, InstalledDccInfo, TargetExecutionMeta,
    TargetTransport, WebappTarget,
};

const BUNDLED_CATALOG: &str = include_str!("../../../../../meshy-dcc-catalog.yml");
const DEFAULT_IMPORT_SKILL: &str = "meshy-import";
const DEFAULT_IMPORT_TOOL: &str = "meshy_import__import_asset";

/// Provider hook for installed DCC metadata (allows deterministic tests without
/// reading host receipts or user directories).
pub type InstalledDccProvider = Arc<dyn Fn() -> Vec<InstalledDccInfo> + Send + Sync>;

/// Native Core adapter discovery and import execution backed by [`GatewayState`].
#[derive(Clone)]
pub struct CoreAdapterExecutor {
    gateway: GatewayState,
    installed_provider: InstalledDccProvider,
}

impl CoreAdapterExecutor {
    #[must_use]
    pub fn new(gateway: GatewayState) -> Self {
        let registry_dir = gateway.registry.registry_dir().to_path_buf();
        let installed_provider: InstalledDccProvider =
            Arc::new(move || discover_installed_dccs(&registry_dir));
        Self {
            gateway,
            installed_provider,
        }
    }

    #[must_use]
    pub fn with_installed_provider(
        gateway: GatewayState,
        installed_provider: InstalledDccProvider,
    ) -> Self {
        Self {
            gateway,
            installed_provider,
        }
    }

    /// Return the sanitized list of installed DCC adapters (no filesystem paths).
    #[must_use]
    pub fn installed_dccs(&self) -> Vec<InstalledDccInfo> {
        (self.installed_provider)()
    }

    /// Return all normalized lowercase DCC types that currently have a live
    /// native Core adapter connected (used to suppress legacy bridge duplicates).
    pub async fn connected_native_dccs(&self) -> HashSet<String> {
        self.gateway
            .live_instances_async()
            .await
            .into_iter()
            .map(|entry| normalize_dcc(&entry.dcc_type))
            .collect()
    }

    fn build_target_from_entry(&self, entry: &ServiceEntry) -> Option<WebappTarget> {
        let (import_contract, execution_meta) = self.resolve_import_contract(entry)?;
        let status = instance_status_from_entry(entry, entry.is_stale(self.gateway.stale_timeout));
        let status_str = serde_json::to_value(status.status)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "available".to_string());
        let display_name = sanitized_display_name(entry);
        Some(WebappTarget {
            instance_id: entry.instance_id.to_string(),
            instance_short: instance_short(&entry.instance_id),
            dcc_type: normalize_dcc(&entry.dcc_type),
            display_name,
            host_version: entry.version.clone(),
            adapter_version: entry.adapter_version.clone(),
            status: status_str,
            transport: TargetTransport::CoreAdapter,
            import_contract,
            execution_meta,
        })
    }

    /// Parse `capabilities.meshy_import` from adapter metadata, falling back cleanly
    /// to discovering `meshy_import__import_asset` in the gateway capability index.
    fn resolve_import_contract(
        &self,
        entry: &ServiceEntry,
    ) -> Option<(ImportContract, TargetExecutionMeta)> {
        if let Some(cap_val) = extract_meshy_import_capability(entry) {
            if cap_val.is_null() || cap_val.as_bool() == Some(false) {
                return None;
            }
            if let Some(obj) = cap_val.as_object() {
                let contract = parse_import_contract_object(obj);
                let meta = parse_execution_meta_object(obj);
                return Some((contract, meta));
            }
        }

        // Fallback: inspect capability index for `meshy_import__import_asset` or `meshy-import`.
        let snapshot = self.gateway.capability_index.snapshot();
        if let Some(record) = snapshot.records.iter().find(|r| {
            r.instance_id == entry.instance_id
                && (r.backend_tool == DEFAULT_IMPORT_TOOL
                    || r.callable_id == DEFAULT_IMPORT_TOOL
                    || r.skill_name
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case(DEFAULT_IMPORT_SKILL)))
        }) {
            let mut meta = TargetExecutionMeta::default();
            if let Some(ref skill) = record.skill_name
                && !skill.is_empty()
            {
                meta.skill = skill.clone();
            }
            if !record.backend_tool.is_empty() {
                meta.tool = record.backend_tool.clone();
            }
            return Some((ImportContract::default(), meta));
        }

        // Connected live adapter that hasn't published capabilities or synced its index yet:
        // expose default contract; skill load + tool discovery validates support at import time.
        Some((ImportContract::default(), TargetExecutionMeta::default()))
    }

    fn find_indexed_import_slug(
        &self,
        instance_id: uuid::Uuid,
        expected_tool: &str,
    ) -> Option<String> {
        let snapshot = self.gateway.capability_index.snapshot();
        snapshot
            .records
            .iter()
            .find(|record| {
                record.instance_id == instance_id
                    && record.loaded
                    && (record.backend_tool == expected_tool || record.callable_id == expected_tool)
            })
            .map(|record| record.tool_slug.clone())
    }
}

#[async_trait::async_trait]
impl TargetSource for CoreAdapterExecutor {
    fn transport(&self) -> TargetTransport {
        TargetTransport::CoreAdapter
    }

    async fn discover_targets(&self, _exclude_dccs: &HashSet<String>) -> Vec<WebappTarget> {
        let live = self.gateway.live_instances_async().await;
        let mut targets: Vec<WebappTarget> = live
            .iter()
            .filter_map(|entry| self.build_target_from_entry(entry))
            .collect();
        targets.sort_by(|a, b| {
            a.dcc_type
                .cmp(&b.dcc_type)
                .then(a.instance_id.cmp(&b.instance_id))
        });
        targets
    }
}

#[async_trait::async_trait]
impl ImportExecutor for CoreAdapterExecutor {
    fn transport(&self) -> TargetTransport {
        TargetTransport::CoreAdapter
    }

    async fn execute_import(
        &self,
        target: &WebappTarget,
        request: &ImportExecutionRequest,
    ) -> ImportExecutionOutcome {
        let Some(staged) = request.staged_asset.as_ref() else {
            return ImportExecutionOutcome::Error {
                code: "missing_staged_asset".to_string(),
                message: "internal error: no staged asset available for adapter import".to_string(),
                details: None,
                retryable: false,
            };
        };

        let Ok(instance_uuid) = uuid::Uuid::parse_str(&target.instance_id) else {
            return ImportExecutionOutcome::Error {
                code: "invalid_instance_id".to_string(),
                message: format!("invalid instance_id '{}'", target.instance_id),
                details: None,
                retryable: false,
            };
        };

        let live = self.gateway.live_instances_async().await;
        let Some(entry) = live.into_iter().find(|e| e.instance_id == instance_uuid) else {
            return ImportExecutionOutcome::Error {
                code: "instance_offline".to_string(),
                message: format!(
                    "target instance {} ({}) is no longer online",
                    target.instance_short, target.dcc_type
                ),
                details: None,
                retryable: true,
            };
        };

        if !safe_discovery_target(&entry) {
            return ImportExecutionOutcome::Error {
                code: "unsafe_backend_target".to_string(),
                message: "target instance rejected by gateway safety policy".to_string(),
                details: None,
                retryable: false,
            };
        }

        let skill_name = target.execution_meta.skill.as_str();
        let tool_name = target.execution_meta.tool.as_str();

        // Ensure the import skill is loaded on the target instance before invoking the tool.
        if self
            .find_indexed_import_slug(instance_uuid, tool_name)
            .is_none()
        {
            let load_args = json!({
                "skill_name": skill_name,
                "instance_id": target.instance_id,
                "dcc": target.dcc_type,
            });
            let (load_text, load_err) = tool_load_skill(&self.gateway, &load_args).await;
            if load_err {
                tracing::debug!(
                    instance_id = %target.instance_id,
                    skill = %skill_name,
                    response = %load_text,
                    "load_skill returned non-ok before import dispatch; continuing to tool invocation"
                );
            }
        }

        let mut args = Map::new();
        args.insert(
            "path".to_string(),
            Value::String(staged.primary_file.to_string_lossy().into_owned()),
        );
        args.insert("format".to_string(), Value::String(staged.format.clone()));
        if let Some(ref name) = request.name {
            args.insert("name".to_string(), Value::String(name.clone()));
        }
        if let Some(ref tex_dir) = staged.texture_dir {
            args.insert(
                "texture_dir".to_string(),
                Value::String(tex_dir.to_string_lossy().into_owned()),
            );
        }
        if let Some(animation) = request.animation {
            args.insert("animation".to_string(), Value::Bool(animation));
        }
        if let Some(frame_rate) = request.frame_rate {
            args.insert("frame_rate".to_string(), json!(frame_rate));
        }
        if let Some(ref sim_ready) = request.sim_ready {
            args.insert("sim_ready".to_string(), sim_ready.clone());
        }
        args.insert(
            "conflict_policy".to_string(),
            Value::String(request.conflict_policy.as_str().to_string()),
        );
        let arguments = Value::Object(args);

        let raw_result = if let Some(slug) = self.find_indexed_import_slug(instance_uuid, tool_name)
        {
            match call_service(&self.gateway, &slug, arguments, None, None, None).await {
                Ok(value) => Ok(value),
                Err(err) => Err((
                    err.kind.to_string(),
                    err.message,
                    err.retryable.unwrap_or(false),
                )),
            }
        } else {
            let url = entry_mcp_url(&entry);
            let params = json!({
                "name": tool_name,
                "arguments": arguments,
            });
            match call_backend(
                &self.gateway.http_client,
                &self.gateway.resilience,
                &url,
                "tools/call",
                Some(params),
                Some(request.request_id.clone()),
                self.gateway.backend_timeout,
            )
            .await
            {
                Ok(value) => Ok(value),
                Err(err) => Err(("backend_call_failed".to_string(), err, true)),
            }
        };

        match raw_result {
            Ok(value) => parse_adapter_import_result(&value),
            Err((code, message, retryable)) => ImportExecutionOutcome::Error {
                code,
                message,
                details: None,
                retryable,
            },
        }
    }
}

/// Extract `capabilities.meshy_import` from `ServiceEntry.extras` or `ServiceEntry.metadata`.
fn extract_meshy_import_capability(entry: &ServiceEntry) -> Option<Value> {
    if let Some(cap) = entry
        .extras
        .get("capabilities")
        .and_then(|caps| caps.get("meshy_import"))
    {
        return Some(cap.clone());
    }
    if let Some(cap) = entry.extras.get("meshy_import") {
        return Some(cap.clone());
    }
    if let Some(raw_caps) = entry.metadata.get("capabilities")
        && let Ok(parsed) = serde_json::from_str::<Value>(raw_caps)
        && let Some(cap) = parsed.get("meshy_import")
    {
        return Some(cap.clone());
    }
    if let Some(raw_import) = entry.metadata.get("meshy_import")
        && let Ok(parsed) = serde_json::from_str::<Value>(raw_import)
    {
        return Some(parsed);
    }
    None
}

fn parse_import_contract_object(obj: &Map<String, Value>) -> ImportContract {
    let mut contract = ImportContract::default();
    if let Some(formats) = obj.get("formats").and_then(Value::as_array) {
        let parsed: Vec<String> = formats
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !parsed.is_empty() {
            contract.formats = parsed;
        }
    }
    if let Some(v) = obj.get("accepts_animation").and_then(Value::as_bool) {
        contract.accepts_animation = v;
    }
    if let Some(v) = obj.get("max_file_size_mb").and_then(Value::as_u64)
        && v > 0
    {
        contract.max_file_size_mb = v.min(DEFAULT_MAX_FILE_SIZE_MB);
    }
    if let Some(v) = obj.get("readback_guaranteed").and_then(Value::as_bool) {
        contract.readback_guaranteed = v;
    }
    if let Some(v) = obj
        .get("supports_project_open_options")
        .and_then(Value::as_bool)
    {
        contract.supports_project_open_options = v;
    }
    contract
}

fn parse_execution_meta_object(obj: &Map<String, Value>) -> TargetExecutionMeta {
    let mut meta = TargetExecutionMeta::default();
    if let Some(skill) = obj
        .get("skill")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        meta.skill = skill.to_string();
    }
    if let Some(tool) = obj
        .get("tool")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        meta.tool = tool.to_string();
    }
    if let Some(staging) = obj
        .get("staging")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        meta.staging = Some(staging.to_string());
    }
    meta
}

/// Parse an adapter `meshy_import__import_asset` tool response into a normalized outcome.
///
/// Unwraps standard MCP envelopes (`content[0].text`, `structuredContent`, `output`, `context`)
/// so adapters using `skill_success` / `skill_error` or direct JSON objects all normalize cleanly.
pub(crate) fn parse_adapter_import_result(raw: &Value) -> ImportExecutionOutcome {
    let payload = unwrap_tool_payload(raw);

    // 1. Check `needs_action` (e.g. Painter `project_already_open`).
    if let Some(needs_action) = find_needs_action_node(&payload) {
        let code = needs_action
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("needs_action")
            .to_string();
        let message = needs_action
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| payload.get("message").and_then(Value::as_str))
            .unwrap_or("Host requires user action before completing the import")
            .to_string();
        let details = needs_action
            .get("details")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| needs_action.clone());
        return ImportExecutionOutcome::NeedsAction {
            code,
            message,
            details,
        };
    }

    // 2. Check explicit error signals.
    let is_error = raw.get("isError").and_then(Value::as_bool) == Some(true)
        || payload.get("isError").and_then(Value::as_bool) == Some(true)
        || payload.get("success").and_then(Value::as_bool) == Some(false)
        || payload.get("ok").and_then(Value::as_bool) == Some(false)
        || payload.get("status").and_then(Value::as_str) == Some("error");
    if is_error {
        let code = payload
            .get("code")
            .or_else(|| payload.pointer("/context/code"))
            .and_then(Value::as_str)
            .unwrap_or("import_failed")
            .to_string();
        let message = payload
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| payload.get("message").and_then(Value::as_str))
            .or_else(|| payload.pointer("/context/error").and_then(Value::as_str))
            .unwrap_or("Adapter reported an import failure")
            .to_string();
        let retryable = payload
            .get("retryable")
            .or_else(|| payload.pointer("/context/retryable"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return ImportExecutionOutcome::Error {
            code,
            message,
            details: payload.get("context").cloned(),
            retryable,
        };
    }

    // 3. Success: extract readback proof.
    let readback = payload
        .get("readback")
        .or_else(|| payload.pointer("/context/readback"))
        .or_else(|| payload.pointer("/output/readback"))
        .or_else(|| payload.pointer("/output/context/readback"))
        .cloned();
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string);

    ImportExecutionOutcome::Ok { readback, message }
}

fn unwrap_tool_payload(raw: &Value) -> Value {
    // Check `structuredContent` first.
    if let Some(sc) = raw.get("structuredContent").filter(|v| v.is_object()) {
        return unwrap_output_layer(sc);
    }
    // Check `output` (used by REST `/v1/call` responses).
    if let Some(output) = raw.get("output").filter(|v| v.is_object()) {
        return unwrap_tool_payload(output);
    }
    // Check MCP `content: [{ type: "text", text: "<json>" }]`.
    if let Some(items) = raw.get("content").and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str)
                && let Ok(parsed) = serde_json::from_str::<Value>(text)
                && parsed.is_object()
            {
                return unwrap_output_layer(&parsed);
            }
        }
    }
    unwrap_output_layer(raw)
}

fn unwrap_output_layer(val: &Value) -> Value {
    if let Some(inner) = val.get("output").filter(|v| v.is_object()) {
        return inner.clone();
    }
    val.clone()
}

fn find_needs_action_node(payload: &Value) -> Option<&Value> {
    if is_needs_action_object(payload) {
        return Some(payload);
    }
    if let Some(ctx) = payload.get("context")
        && is_needs_action_object(ctx)
    {
        return Some(ctx);
    }
    if let Some(inner) = payload.get("result")
        && is_needs_action_object(inner)
    {
        return Some(inner);
    }
    None
}

fn is_needs_action_object(val: &Value) -> bool {
    val.get("status").and_then(Value::as_str) == Some("needs_action")
        || val.get("code").and_then(Value::as_str) == Some("project_already_open")
}

/// Produce a human-friendly display name for an instance without leaking absolute paths.
fn sanitized_display_name(entry: &ServiceEntry) -> String {
    if let Some(ref name) = entry.display_name {
        let trimmed = name.trim();
        if !trimmed.is_empty() && !looks_like_absolute_path(trimmed) {
            return trimmed.to_string();
        }
    }
    let dcc_label = meshy_dcc_models::DccName::parse(&entry.dcc_type)
        .display_name()
        .to_string();
    if let Some(ref scene) = entry.scene
        && let Some(base) = Path::new(scene).file_name().and_then(|s| s.to_str())
        && !base.is_empty()
    {
        return format!("{dcc_label} ({base})");
    }
    dcc_label
}

fn looks_like_absolute_path(s: &str) -> bool {
    s.starts_with('/')
        || s.starts_with("\\\\")
        || (s.len() >= 3
            && s.as_bytes()[1] == b':'
            && (s.as_bytes()[2] == b'\\' || s.as_bytes()[2] == b'/'))
}

pub(crate) fn normalize_dcc(dcc: &str) -> String {
    dcc.trim().to_ascii_lowercase()
}

/// Read install receipts + bundled catalog + launch plans to summarize installed DCCs.
///
/// Strictly omits every absolute path (`project`, `package_dir`, `executable`).
pub(crate) fn discover_installed_dccs(registry_dir: &Path) -> Vec<InstalledDccInfo> {
    let catalog_entries = meshy_dcc_catalog::load_from_str(BUNDLED_CATALOG).unwrap_or_default();
    let receipts = meshy_dcc_lifecycle::application::install::receipt::list();
    let transition = meshy_dcc_paths::transition_registry_dir(registry_dir);
    classify_installed_dccs_from_receipts(
        &catalog_entries,
        &receipts,
        registry_dir,
        transition.as_deref(),
    )
}

/// Pure classifier combining bundled catalog declarations, install receipts,
/// and launch plan files so global vs per-project auto-launch rules stay
/// deterministic and unit-testable. Launch plans are looked up in
/// `registry_dir`, then in the `transition` registry (read only).
pub(crate) fn classify_installed_dccs_from_receipts(
    catalog_entries: &[meshy_dcc_catalog::CatalogEntry],
    receipts: &[meshy_dcc_lifecycle::application::install::receipt::InstallReceipt],
    registry_dir: &Path,
    transition: Option<&Path>,
) -> Vec<InstalledDccInfo> {
    let mut catalog_by_dcc: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    for entry in catalog_entries {
        // Placeholders without an install block carry no host facts; skipping them
        // lets receipts decide for hosts installed from a newer signed catalog.
        if !entry.tags.iter().any(|t| t.eq_ignore_ascii_case("adapter")) || entry.install.is_none()
        {
            continue;
        }
        let per_project = entry.install.as_ref().is_some_and(|install| {
            install
                .host
                .iter()
                .chain(install.platforms.values().filter_map(|p| p.host.as_ref()))
                .any(|host| !host.project_steps.is_empty())
        });
        let has_launch_template = entry.install.as_ref().is_some_and(|install| {
            install
                .host
                .iter()
                .chain(install.platforms.values().filter_map(|p| p.host.as_ref()))
                .any(|host| host.launch.is_some())
        });
        for dcc in &entry.dcc {
            let key =
                meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(dcc);
            if !key.is_empty() {
                catalog_by_dcc.insert(key, (per_project, has_launch_template));
            }
        }
    }

    let mut installed: BTreeMap<String, InstalledDccInfo> = BTreeMap::new();

    for receipt in receipts {
        let dcc = normalize_dcc(&receipt.dcc_type);
        let lookup_key =
            meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(&dcc);
        let launch_plan_exists =
            meshy_dcc_lifecycle::application::instance_launch::plan::state_plan(
                registry_dir,
                transition,
                &dcc,
            )
            .is_some();

        // Catalog declarations are authoritative for built-in hosts: an incidental
        // `project` path on an older receipt must not turn a global host (e.g.
        // Blender, Painter, Maya, 3ds Max, Houdini) into a non-launchable per-project host.
        let (per_project, can_auto_launch) = match catalog_by_dcc.get(&lookup_key).copied() {
            Some((catalog_per_project, catalog_launchable)) => (
                catalog_per_project,
                !catalog_per_project && (launch_plan_exists || catalog_launchable),
            ),
            None => {
                let is_per_project = receipt.project.is_some();
                (is_per_project, !is_per_project && launch_plan_exists)
            }
        };

        installed.insert(
            dcc.clone(),
            InstalledDccInfo {
                display_name: meshy_dcc_models::DccName::parse(&dcc)
                    .display_name()
                    .to_string(),
                dcc_type: dcc,
                adapter_version: Some(receipt.adapter_version.clone()),
                per_project,
                can_auto_launch,
                installed: true,
            },
        );
    }

    installed.into_values().collect()
}

/// Resolve the launch argv template declared in the bundled catalog for a global host.
pub(crate) fn catalog_launch_template(dcc_type: &str) -> Option<Vec<String>> {
    let target_key =
        meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(dcc_type);
    let entries = meshy_dcc_catalog::load_from_str(BUNDLED_CATALOG).ok()?;
    for entry in entries {
        if !entry.tags.iter().any(|t| t.eq_ignore_ascii_case("adapter")) {
            continue;
        }
        let matches_dcc = entry.dcc.iter().any(|d| {
            meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(d)
                == target_key
        });
        if !matches_dcc {
            continue;
        }
        let install = entry.install.as_ref()?;
        let per_project = install
            .host
            .iter()
            .chain(install.platforms.values().filter_map(|p| p.host.as_ref()))
            .any(|h| !h.project_steps.is_empty());
        if per_project {
            return None;
        }
        let platform_key = current_catalog_platform_key();
        if let Some(platform) = install.platforms.get(platform_key)
            && let Some(launch) = platform.host.as_ref().and_then(|h| h.launch.clone())
        {
            return Some(launch);
        }
        if let Some(launch) = install.host.as_ref().and_then(|h| h.launch.clone()) {
            return Some(launch);
        }
    }
    None
}

fn current_catalog_platform_key() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-arm64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        "linux-x86_64"
    }
}

/// Path to a global host's launch plan in the gateway registry directory.
pub(crate) fn launch_plan_file(registry_dir: &Path, dcc_type: &str) -> std::path::PathBuf {
    let key = meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(dcc_type);
    registry_dir
        .join(meshy_dcc_lifecycle::domain::start_instance::LAUNCH_PLAN_DIR_NAME)
        .join(format!("{key}.json"))
}
