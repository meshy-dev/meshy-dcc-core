//! Import targets: live instances and the import tool each one offers.
//!
//! A target's contract and tool come from the adapter's
//! `capabilities.meshy_import` metadata, then from the capability index, then
//! from defaults that the import itself validates. No per-host branches.

use std::path::Path;

use serde_json::{Map, Value};

use meshy_dcc_gateway_core::capability_naming::instance_short;
use meshy_dcc_transport::discovery::types::ServiceEntry;

use super::host::{ImportHost, IndexedTool};
use super::installed::normalize_dcc;
use super::types::{
    DEFAULT_MAX_FILE_SIZE_MB, ImportContract, ImportTarget, TargetExecutionMeta, TargetTransport,
};

const DEFAULT_IMPORT_SKILL: &str = "meshy-import";
const DEFAULT_IMPORT_TOOL: &str = "meshy_import__import_asset";

/// Every live instance as an import target, sorted by DCC type and instance ID.
pub(crate) async fn discover_targets(host: &dyn ImportHost) -> Vec<ImportTarget> {
    let live = host.live_instances().await;
    let mut targets: Vec<ImportTarget> = live
        .iter()
        .filter_map(|entry| build_target(host, entry))
        .collect();
    targets.sort_by(|a, b| {
        a.dcc_type
            .cmp(&b.dcc_type)
            .then(a.instance_id.cmp(&b.instance_id))
    });
    targets
}

fn build_target(host: &dyn ImportHost, entry: &ServiceEntry) -> Option<ImportTarget> {
    let (import_contract, execution_meta) =
        resolve_import_contract(entry, &host.indexed_tools(entry.instance_id))?;
    Some(ImportTarget {
        instance_id: entry.instance_id.to_string(),
        instance_short: instance_short(&entry.instance_id),
        dcc_type: normalize_dcc(&entry.dcc_type),
        display_name: sanitized_display_name(entry),
        host_version: entry.version.clone(),
        adapter_version: entry.adapter_version.clone(),
        status: host.instance_status(entry),
        transport: TargetTransport::CoreAdapter,
        import_contract,
        execution_meta,
    })
}

/// Parse `capabilities.meshy_import` from adapter metadata, falling back cleanly
/// to discovering `meshy_import__import_asset` in the gateway capability index.
fn resolve_import_contract(
    entry: &ServiceEntry,
    indexed: &[IndexedTool],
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
    if let Some(record) = indexed.iter().find(|r| {
        r.backend_tool == DEFAULT_IMPORT_TOOL
            || r.callable_id == DEFAULT_IMPORT_TOOL
            || r.skill_name
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(DEFAULT_IMPORT_SKILL))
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
