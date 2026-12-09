//! Run an import on one exact live instance through the tool its connector
//! declared, and read the connector's `ImportToSceneResult` back.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use meshy_dcc_cloud::asset::StagedAsset;
use meshy_dcc_cloud::import_params::SceneImportRequest;

use super::host::ImportHost;
use super::scrub::{node_name, scrub_message};
use super::types::{ImportTarget, SceneImportDeclaration, ValidatedImportRequest};

/// Most node names a read-back lists.
const MAX_READBACK_NODES: usize = 100;

/// Longest an import call takes, loading its skill included.
pub(crate) const IMPORT_CALL_BUDGET: Duration = Duration::from_secs(120);

/// Policies a `needs_action` may offer besides `cancel`.
const RESOLUTION_POLICIES: &[&str] = &["close_and_new", "import_resource"];

/// Normalized outcome of one import tool call.
#[derive(Debug, Clone)]
pub enum ImportOutcome {
    Ok {
        readback: Value,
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
    },
}

impl ImportOutcome {
    fn error(code: &str, message: impl Into<String>) -> Self {
        Self::Error {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

/// Call the target's declared import tool with the staged asset, which
/// carries animation as `animation` says. The instance must still be live;
/// the call never moves to another instance.
pub(crate) async fn execute_import(
    host: &dyn ImportHost,
    target: &ImportTarget,
    request: &ValidatedImportRequest,
    staged: &StagedAsset,
    textures: &BTreeMap<String, PathBuf>,
    animation: Option<bool>,
) -> ImportOutcome {
    let Some(declaration) = target.declaration.as_ref() else {
        return ImportOutcome::error("internal_error", "the target declared no scene import");
    };
    let Ok(instance_uuid) = uuid::Uuid::parse_str(&target.instance_id) else {
        return ImportOutcome::error("internal_error", "the target has an invalid instance ID");
    };

    let live = host.live_instances().await;
    let Some(entry) = live.into_iter().find(|e| e.instance_id == instance_uuid) else {
        return ImportOutcome::error(
            "instance_offline",
            format!(
                "{} ({}) closed before the import was sent",
                target.display_name, target.instance_short
            ),
        );
    };
    if !host.is_safe_target(&entry) {
        return ImportOutcome::error(
            "internal_error",
            "the gateway's safety policy refused the target instance",
        );
    }

    let started = Instant::now();
    let tool_loaded = host.indexed_tools(instance_uuid).iter().any(|row| {
        row.loaded && (row.backend_tool == declaration.tool || row.callable_id == declaration.tool)
    });
    if !tool_loaded {
        let loaded = tokio::time::timeout(
            IMPORT_CALL_BUDGET,
            host.load_skill(&target.instance_id, &target.dcc_type, &declaration.skill),
        )
        .await
        .unwrap_or_else(|_| Err("timed out".to_string()));
        if let Err(response) = loaded {
            // The tool call below reports a skill that is really missing, and
            // the gateway's policy for a refused one.
            tracing::debug!(
                skill = %declaration.skill,
                response = %scrub_message(&response),
                "loading the import skill did not succeed"
            );
        }
    }
    let budget = IMPORT_CALL_BUDGET.saturating_sub(started.elapsed());
    if budget.is_zero() {
        return ImportOutcome::error(
            "instance_offline",
            format!(
                "{} ({}) did not load its import tool in time; the import was not sent",
                target.display_name, target.instance_short
            ),
        );
    }

    let arguments = import_request(declaration, request, staged, textures, animation);
    match host
        .call_tool(
            &entry,
            &declaration.skill,
            &declaration.tool,
            arguments,
            &request.request_id,
            budget,
        )
        .await
    {
        Ok(value) => {
            parse_import_result(&value, declaration.contract.supports_project_open_options)
        }
        Err(error) => {
            let code = match error.code.as_str() {
                "instance_offline" | "import_failed" | "internal_error" => error.code.as_str(),
                _ => "outcome_unknown",
            };
            ImportOutcome::error(code, error.message)
        }
    }
}

/// The `meshy_dcc_core.asset_import` v1 `ImportToSceneRequest` for the
/// staged asset, in the format it was staged in. Host hints go in `extra`;
/// there are no other top-level keys.
pub(crate) fn import_request(
    declaration: &SceneImportDeclaration,
    request: &ValidatedImportRequest,
    staged: &StagedAsset,
    textures: &BTreeMap<String, PathBuf>,
    animation: Option<bool>,
) -> Value {
    let contract = &declaration.contract;
    SceneImportRequest {
        local_path: &staged.primary_file,
        format: &staged.format,
        name: request.name.as_deref(),
        animation: animation.filter(|_| contract.accepts_animation),
        conflict_policy: contract
            .supports_project_open_options
            .then(|| request.conflict_policy.as_str()),
        textures,
    }
    .to_arguments()
}

/// Judge a connector's answer: `ImportToSceneResult`, directly
/// or in a `context` or `data` envelope, possibly inside MCP content or the
/// `output` of a REST call answer (`{slug, output, request_id}`).
pub fn parse_import_result(raw: &Value, supports_project_options: bool) -> ImportOutcome {
    let raw = raw
        .get("output")
        .filter(|_| raw.get("slug").is_some())
        .unwrap_or(raw);
    let payload = unwrap_tool_payload(raw);
    let result = ["context", "data"]
        .iter()
        .filter_map(|key| payload.get(*key))
        .find(|inner| inner.get("success").is_some() || inner.get("imported_nodes").is_some())
        .unwrap_or(&payload);
    let flagged_error = raw.get("isError").and_then(Value::as_bool) == Some(true);
    let success = result
        .get("success")
        .or_else(|| payload.get("success"))
        .and_then(Value::as_bool);

    if success == Some(true) && !flagged_error {
        let nodes: Vec<&str> = result
            .get("imported_nodes")
            .and_then(Value::as_array)
            .map(|nodes| nodes.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if nodes.is_empty() {
            return ImportOutcome::error(
                "readback_empty",
                "the connector reported success but read back no imported objects",
            );
        }
        let home = dirs::home_dir();
        let listed: Vec<String> = nodes
            .iter()
            .take(MAX_READBACK_NODES)
            .map(|name| node_name(name, home.as_deref()))
            .collect();
        let warnings: Vec<Value> = result
            .get("warnings")
            .and_then(Value::as_array)
            .map(|warnings| {
                warnings
                    .iter()
                    .filter_map(|warning| {
                        let code = warning.get("code")?.as_str()?;
                        let message = warning.get("message").and_then(Value::as_str).unwrap_or("");
                        Some(json!({"code": code, "message": scrub_message(message)}))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string);
        return ImportOutcome::Ok {
            readback: json!({
                "imported_nodes": listed,
                "imported_count": nodes.len(),
                "warnings": warnings,
            }),
            message,
        };
    }

    if let Some(needs_action) = result
        .pointer("/extra/needs_action")
        .filter(|value| value.is_object())
        && supports_project_options
    {
        return needs_action_outcome(needs_action, result);
    }

    let message = result
        .get("error_message")
        .or_else(|| payload.get("error"))
        .or_else(|| payload.get("message"))
        .and_then(Value::as_str)
        .filter(|message| !message.trim().is_empty())
        .unwrap_or(if success.is_none() && !flagged_error {
            "the connector returned no import result"
        } else {
            "the connector reported that the import failed"
        });
    ImportOutcome::error("import_failed", message)
}

fn needs_action_outcome(needs_action: &Value, result: &Value) -> ImportOutcome {
    let code = needs_action
        .get("code")
        .and_then(Value::as_str)
        .filter(|code| {
            !code.is_empty()
                && code.len() <= 64
                && code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
        .unwrap_or("needs_action")
        .to_string();
    let message = needs_action
        .get("message")
        .or_else(|| result.get("error_message"))
        .and_then(Value::as_str)
        .unwrap_or("The host needs a decision before it imports")
        .to_string();
    let details = needs_action.get("details").unwrap_or(&Value::Null);
    let dirty = details
        .get("dirty")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let file_name = details
        .get("file_name")
        .and_then(Value::as_str)
        .and_then(|name| name.rsplit(['/', '\\']).find(|part| !part.is_empty()))
        .map(|name| Value::String(name.to_string()))
        .unwrap_or(Value::Null);
    let mut allowed: Vec<&str> = Vec::new();
    for policy in details
        .get("allowed_policies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let offered = RESOLUTION_POLICIES.contains(&policy)
            && !(dirty && policy == "close_and_new")
            && !allowed.contains(&policy);
        if offered {
            allowed.push(policy);
        }
    }
    ImportOutcome::NeedsAction {
        code,
        message,
        details: json!({
            "dirty": dirty,
            "file_name": file_name,
            "allowed_policies": allowed,
        }),
    }
}

fn unwrap_tool_payload(raw: &Value) -> Value {
    if let Some(structured) = raw.get("structuredContent").filter(|v| v.is_object()) {
        return structured.clone();
    }
    if let Some(items) = raw.get("content").and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str)
                && let Ok(parsed) = serde_json::from_str::<Value>(text)
                && parsed.is_object()
            {
                return parsed;
            }
        }
    }
    raw.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mcp(body: Value) -> Value {
        json!({"content": [{"type": "text", "text": body.to_string()}], "isError": false})
    }

    #[test]
    fn results_are_judged_as_the_contract_says() {
        let ok = parse_import_result(
            &mcp(json!({"success": true, "context": {"success": true, "imported_nodes": ["A"]}})),
            false,
        );
        assert!(matches!(ok, ImportOutcome::Ok { .. }), "{ok:?}");
        // Direct `ImportToSceneResult` without an envelope.
        let direct = parse_import_result(&json!({"success": true, "imported_nodes": ["A"]}), false);
        assert!(matches!(direct, ImportOutcome::Ok { .. }), "{direct:?}");
        let flagged = parse_import_result(
            &json!({"content": [{"type": "text", "text": json!({"success": true, "imported_nodes": ["A"]}).to_string()}], "isError": true}),
            false,
        );
        assert!(
            matches!(&flagged, ImportOutcome::Error { code, .. } if code == "import_failed"),
            "{flagged:?}"
        );
        let unknown = parse_import_result(&mcp(json!({"status": "done"})), false);
        assert!(
            matches!(&unknown, ImportOutcome::Error { code, .. } if code == "import_failed"),
            "{unknown:?}"
        );
    }

    #[test]
    fn a_rest_call_answer_is_judged_by_its_output() {
        // What the gateway returns for a direct REST call on a connector.
        let rest = |output: Value| {
            json!({"slug": "blender_import_to_scene__import_to_scene", "output": output,
                   "validation_skipped": false, "request_id": "req-1"})
        };
        let ok = parse_import_result(
            &rest(json!({"success": true, "message": "Imported",
                         "context": {"success": true, "imported_nodes": ["Hero"]}})),
            false,
        );
        assert!(
            matches!(&ok, ImportOutcome::Ok { readback, .. } if readback["imported_nodes"] == json!(["Hero"])),
            "{ok:?}"
        );
        let failed = parse_import_result(
            &rest(json!({"success": false, "message": "refused",
                         "context": {"success": false, "imported_nodes": [], "error_message": "refused"}})),
            false,
        );
        assert!(
            matches!(&failed, ImportOutcome::Error { code, .. } if code == "import_failed"),
            "{failed:?}"
        );
    }

    #[test]
    fn needs_action_details_keep_only_documented_keys() {
        let raw = mcp(
            json!({"success": false, "context": {"success": false, "extra": {"needs_action": {
                "code": "project_already_open", "message": "open",
                "details": {"dirty": false, "file_name": "C:\\work\\orb.spp",
                            "allowed_policies": ["import_resource", "close_and_new", "format_disk", "import_resource"],
                            "project_path": "C:\\work\\orb.spp"}
            }}}}),
        );
        let ImportOutcome::NeedsAction { details, code, .. } = parse_import_result(&raw, true)
        else {
            panic!("expected needs_action");
        };
        assert_eq!(code, "project_already_open");
        assert_eq!(
            details,
            json!({"dirty": false, "file_name": "orb.spp", "allowed_policies": ["import_resource", "close_and_new"]})
        );
    }
}
