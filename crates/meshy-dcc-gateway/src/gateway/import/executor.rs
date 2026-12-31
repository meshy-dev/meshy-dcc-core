//! Run an import on one exact live instance through the tool its connector
//! declared, and read the connector's `ImportToSceneResult` back.

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use tokio::time::Instant;

use meshy_dcc_cloud::asset::StagedAsset;
use meshy_dcc_cloud::import_params::{FileContents, SceneImportRequest};
pub use meshy_dcc_lifecycle::application::scene_import::{
    ImportOutcome, import_call_budget, parse_import_result,
};

use super::host::ImportHost;
use super::scrub::scrub_message;
use super::types::{
    ImportDiagnostics, ImportTarget, SceneImportDeclaration, ValidatedImportRequest,
};

/// Call the target's declared import tool with the staged asset, which
/// holds `contents`. The instance must still be live;
/// the call never moves to another instance. Returns the outcome and, for
/// one that did not import, what the service knows of why.
pub(crate) async fn execute_import(
    host: &dyn ImportHost,
    target: &ImportTarget,
    request: &ValidatedImportRequest,
    staged: &StagedAsset,
    textures: &BTreeMap<String, PathBuf>,
    contents: &FileContents,
    job_deadline: Option<Instant>,
) -> (ImportOutcome, ImportDiagnostics) {
    let because = |cause: &'static str| ImportDiagnostics {
        cause: Some(cause),
        ..ImportDiagnostics::default()
    };
    let Some(declaration) = target.declaration.as_ref() else {
        let outcome = ImportOutcome::error("internal_error", "the target declared no scene import");
        return (outcome, ImportDiagnostics::default());
    };
    let Ok(instance_uuid) = uuid::Uuid::parse_str(&target.instance_id) else {
        let outcome =
            ImportOutcome::error("internal_error", "the target has an invalid instance ID");
        return (outcome, ImportDiagnostics::default());
    };

    let live = host.live_instances().await;
    let Some(entry) = live.into_iter().find(|e| e.instance_id == instance_uuid) else {
        let outcome = ImportOutcome::error(
            "instance_offline",
            format!(
                "{} ({}) closed before the import was sent",
                target.display_name, target.instance_short
            ),
        );
        return (outcome, because("instance_closed"));
    };
    if !host.is_safe_target(&entry) {
        let outcome = ImportOutcome::error(
            "internal_error",
            "the gateway's safety policy refused the target instance",
        );
        return (outcome, because("unsafe_target"));
    }

    let deadline = Instant::now()
        + import_call_budget(
            contents,
            declaration.contract.accepts_animation,
            &staged.format,
        );
    let deadline = job_deadline.map_or(deadline, |end| end.min(deadline));
    let tool_loaded = host.indexed_tools(instance_uuid).iter().any(|row| {
        row.loaded && (row.backend_tool == declaration.tool || row.callable_id == declaration.tool)
    });
    if !tool_loaded {
        let loaded = tokio::time::timeout_at(
            deadline,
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
    let budget = deadline.saturating_duration_since(Instant::now());
    if budget.is_zero() {
        let outcome = ImportOutcome::error(
            "instance_offline",
            format!(
                "{} ({}) did not load its import tool in time; the import was not sent",
                target.display_name, target.instance_short
            ),
        );
        return (outcome, because("skill_load_timeout"));
    }

    let arguments = import_request(declaration, request, staged, textures, contents);
    let call = host.call_tool(
        &entry,
        &declaration.skill,
        &declaration.tool,
        arguments,
        &request.request_id,
        budget,
    );
    match tokio::time::timeout_at(deadline, call)
        .await
        .unwrap_or_else(|_| {
            Err(super::host::HostError::new(
                "outcome_unknown",
                "The connector did not answer in time.",
                false,
            ))
        }) {
        Ok(value) => {
            let outcome =
                parse_import_result(&value, declaration.contract.supports_project_open_options);
            let diagnostics = match &outcome {
                ImportOutcome::Ok { .. } => ImportDiagnostics::default(),
                _ => ImportDiagnostics {
                    tool_result: Some(value.into()),
                    ..ImportDiagnostics::default()
                },
            };
            (outcome, diagnostics)
        }
        Err(error) => {
            let code = match error.code.as_str() {
                "instance_offline" | "import_failed" | "internal_error" => error.code.as_str(),
                _ => "outcome_unknown",
            };
            let diagnostics = ImportDiagnostics {
                service_error: error.service_error,
                cause: error.cause,
                ..ImportDiagnostics::default()
            };
            (ImportOutcome::error(code, error.message), diagnostics)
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
    contents: &FileContents,
) -> Value {
    let contract = &declaration.contract;
    SceneImportRequest {
        local_path: &staged.primary_file,
        model_name: &staged.model_name,
        format: &staged.format,
        name: request.name.as_deref(),
        animation: contents.animation.filter(|_| contract.accepts_animation),
        skeletal: contents.skeletal,
        animation_names: contents
            .animation_names
            .as_ref()
            .filter(|_| contract.accepts_animation),
        conflict_policy: contract
            .supports_project_open_options
            .then(|| request.conflict_policy.as_str()),
        textures,
    }
    .to_arguments()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
