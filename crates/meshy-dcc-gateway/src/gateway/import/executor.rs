//! Run an import on one exact live instance and normalize the adapter's answer.

use serde_json::{Map, Value, json};

use meshy_dcc_cloud::asset::StagedAsset;

use super::host::ImportHost;
use super::types::{ImportTarget, ValidatedImportRequest};

/// Normalized outcome of one import tool call.
#[derive(Debug, Clone)]
pub(crate) enum ImportOutcome {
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

impl ImportOutcome {
    fn error(code: &str, message: impl Into<String>, retryable: bool) -> Self {
        Self::Error {
            code: code.to_string(),
            message: message.into(),
            details: None,
            retryable,
        }
    }
}

/// Call the target's import tool with the staged asset. The instance must
/// still be live; the call never moves to another instance.
pub(crate) async fn execute_import(
    host: &dyn ImportHost,
    target: &ImportTarget,
    request: &ValidatedImportRequest,
    staged: &StagedAsset,
) -> ImportOutcome {
    let Ok(instance_uuid) = uuid::Uuid::parse_str(&target.instance_id) else {
        return ImportOutcome::error(
            "invalid_instance_id",
            format!("invalid instance_id '{}'", target.instance_id),
            false,
        );
    };

    let live = host.live_instances().await;
    let Some(entry) = live.into_iter().find(|e| e.instance_id == instance_uuid) else {
        return ImportOutcome::error(
            "instance_offline",
            format!(
                "target instance {} ({}) is no longer online",
                target.instance_short, target.dcc_type
            ),
            true,
        );
    };

    if !host.is_safe_target(&entry) {
        return ImportOutcome::error(
            "unsafe_backend_target",
            "target instance rejected by gateway safety policy",
            false,
        );
    }

    let skill_name = target.execution_meta.skill.as_str();
    let tool_name = target.execution_meta.tool.as_str();

    // Ensure the import skill is loaded on the target instance before invoking the tool.
    let tool_loaded = host
        .indexed_tools(instance_uuid)
        .iter()
        .any(|row| row.loaded && (row.backend_tool == tool_name || row.callable_id == tool_name));
    if !tool_loaded
        && let Err(load_text) = host
            .load_skill(&target.instance_id, &target.dcc_type, skill_name)
            .await
    {
        tracing::debug!(
            instance_id = %target.instance_id,
            skill = %skill_name,
            response = %load_text,
            "load_skill returned non-ok before import dispatch; continuing to tool invocation"
        );
    }

    let arguments = import_arguments(request, staged);
    match host
        .call_tool(&entry, tool_name, arguments, &request.request_id)
        .await
    {
        Ok(value) => parse_adapter_import_result(&value),
        Err(err) => ImportOutcome::Error {
            code: err.code,
            message: err.message,
            details: None,
            retryable: err.retryable,
        },
    }
}

fn import_arguments(request: &ValidatedImportRequest, staged: &StagedAsset) -> Value {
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
    Value::Object(args)
}

/// Parse an adapter `meshy_import__import_asset` tool response into a normalized outcome.
///
/// Unwraps standard MCP envelopes (`content[0].text`, `structuredContent`, `output`, `context`)
/// so adapters using `skill_success` / `skill_error` or direct JSON objects all normalize cleanly.
pub(crate) fn parse_adapter_import_result(raw: &Value) -> ImportOutcome {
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
        return ImportOutcome::NeedsAction {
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
        return ImportOutcome::Error {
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

    ImportOutcome::Ok { readback, message }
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
