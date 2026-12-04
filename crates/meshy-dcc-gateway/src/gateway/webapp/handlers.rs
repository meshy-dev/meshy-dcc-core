//! HTTP handlers for `/webapp/v1/*`.

use std::collections::HashSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use uuid::Uuid;

use super::WebappState;
use super::core_adapter::normalize_dcc;
use super::jobs::{spawn_auto_launch_import_job, spawn_import_job, spawn_resolve_job};
use super::traits::TargetSource;
use super::types::{
    CandidateInstance, ConflictPolicy, ImportAcceptedResponse, JobStatus, ResolveJobRequest,
    StatusResponse, TargetsResponse, ValidatedImportRequest, WEBAPP_PROTOCOL_VERSION,
    WebappErrorResponse, WebappTarget,
};

const ALLOWED_IMPORT_KEYS: &[&str] = &[
    "request_id",
    "dcc_type",
    "instance_id",
    "url",
    "format",
    "name",
    "animation",
    "frame_rate",
    "sim_ready",
    "conflict_policy",
    "auto_launch_confirmed",
];

const FORBIDDEN_IMPORT_KEYS: &[&str] = &[
    "tool_slug",
    "tool",
    "path",
    "local_path",
    "file_path",
    "script",
    "code",
    "command",
    "arguments",
];

fn err_response(status: StatusCode, body: WebappErrorResponse) -> Response {
    (status, Json(body)).into_response()
}

fn bad_request(code: &str, message: impl Into<String>) -> Response {
    err_response(
        StatusCode::BAD_REQUEST,
        WebappErrorResponse::new(code, message),
    )
}

/// The response while website imports are off ([`super::WEBAPP_IMPORT_ENV`]).
fn import_not_enabled() -> Response {
    err_response(
        StatusCode::FORBIDDEN,
        WebappErrorResponse::new(super::IMPORT_NOT_ENABLED, super::IMPORT_NOT_ENABLED_MESSAGE),
    )
}

fn gateway_ui_url(state: &WebappState) -> Option<String> {
    let port = state.gateway.own_port;
    if port == 0 {
        return None;
    }
    Some(format!("http://127.0.0.1:{port}/admin"))
}

/// `GET /webapp/v1/status`
pub async fn handle_status(State(state): State<WebappState>) -> Response {
    let payload = StatusResponse {
        protocol_version: WEBAPP_PROTOCOL_VERSION,
        core_version: state.gateway.server_version.clone(),
        service_mode: state.service_mode(),
        legacy_bridge_compat: state.legacy_executor.is_enabled(),
        port_conflict_fallback: state.port_conflict_fallback(),
        import_enabled: state.import_enabled,
        ui_url: gateway_ui_url(&state),
    };
    (StatusCode::OK, Json(payload)).into_response()
}

/// `GET /webapp/v1/targets`
pub async fn handle_targets(State(state): State<WebappState>) -> Response {
    let instances = collect_combined_targets(&state).await;
    let installed_dccs = state.core_executor.installed_dccs();
    let payload = TargetsResponse {
        protocol_version: WEBAPP_PROTOCOL_VERSION,
        instances,
        installed_dccs,
        ui_url: gateway_ui_url(&state),
    };
    (StatusCode::OK, Json(payload)).into_response()
}

/// `POST /webapp/v1/import`
pub async fn handle_import(State(state): State<WebappState>, Json(raw): Json<Value>) -> Response {
    if !state.import_enabled {
        return import_not_enabled();
    }
    let validated = match validate_import_payload(&state, &raw) {
        Ok(req) => req,
        Err(resp) => return resp,
    };

    let targets = collect_combined_targets(&state).await;
    let matching: Vec<WebappTarget> = targets
        .into_iter()
        .filter(|t| t.dcc_type == validated.dcc_type)
        .collect();

    if let Some(ref requested_id) = validated.instance_id {
        let needle = requested_id.trim().to_ascii_lowercase();
        if needle.len() < 4 {
            return bad_request(
                "invalid_instance_id",
                "instance_id must be at least 4 characters",
            );
        }
        let narrowed: Vec<WebappTarget> = matching
            .into_iter()
            .filter(|t| {
                let id_lc = t.instance_id.to_ascii_lowercase();
                let short_lc = t.instance_short.to_ascii_lowercase();
                id_lc == needle || short_lc == needle || id_lc.starts_with(&needle)
            })
            .collect();
        match narrowed.len() {
            0 => {
                return err_response(
                    StatusCode::NOT_FOUND,
                    WebappErrorResponse::new(
                        "instance_not_found",
                        format!(
                            "no live {} instance matches instance_id '{requested_id}'",
                            validated.dcc_type
                        ),
                    ),
                );
            }
            1 => {
                let target = narrowed.into_iter().next().unwrap();
                return admit_target_import(&state, target, validated);
            }
            _ => {
                let mut err = WebappErrorResponse::new(
                    "ambiguous_instance",
                    format!(
                        "multiple {} instances match instance_id prefix '{requested_id}'; specify a full instance_id",
                        validated.dcc_type
                    ),
                );
                err.candidates = Some(narrowed.iter().map(CandidateInstance::from).collect());
                return err_response(StatusCode::CONFLICT, err);
            }
        }
    }

    match matching.len() {
        0 => handle_no_live_instance(&state, validated),
        1 => {
            let target = matching.into_iter().next().unwrap();
            admit_target_import(&state, target, validated)
        }
        _ => {
            let mut err = WebappErrorResponse::new(
                "ambiguous_instance",
                format!(
                    "multiple {} instances are connected; select an explicit instance_id",
                    validated.dcc_type
                ),
            );
            err.candidates = Some(matching.iter().map(CandidateInstance::from).collect());
            err_response(StatusCode::CONFLICT, err)
        }
    }
}

fn handle_no_live_instance(state: &WebappState, validated: ValidatedImportRequest) -> Response {
    let installed = state.core_executor.installed_dccs();
    let Some(info) = installed
        .into_iter()
        .find(|dcc| dcc.dcc_type == validated.dcc_type && dcc.installed)
    else {
        return err_response(
            StatusCode::NOT_FOUND,
            WebappErrorResponse::new(
                "adapter_not_installed",
                format!("no {} adapter is installed or running", validated.dcc_type),
            ),
        );
    };

    if info.per_project {
        let mut err = WebappErrorResponse::new(
            "project_host_not_running",
            format!(
                "{} is a per-project host and is not currently running; open the target project first",
                info.display_name
            ),
        );
        err.per_project = Some(true);
        return err_response(StatusCode::CONFLICT, err);
    }

    if info.can_auto_launch {
        if !validated.auto_launch_confirmed {
            let mut err = WebappErrorResponse::new(
                "host_not_running",
                format!(
                    "{} is installed but not running; confirm auto-launch to start it",
                    info.display_name
                ),
            );
            err.can_auto_launch = Some(true);
            return err_response(StatusCode::CONFLICT, err);
        }

        let request_id = validated.request_id.clone();
        let (job_id, stage) = spawn_auto_launch_import_job(
            state.jobs.clone(),
            state.asset_fetcher.clone(),
            state.core_executor.clone(),
            state.legacy_executor.clone(),
            state.gateway.registry.registry_dir().to_path_buf(),
            validated,
        );
        return (
            StatusCode::ACCEPTED,
            Json(ImportAcceptedResponse {
                job_id,
                request_id,
                status: JobStatus::Running,
                stage,
            }),
        )
            .into_response();
    }

    let mut err = WebappErrorResponse::new(
        "host_not_running",
        format!(
            "{} is installed but not currently running; open it and retry",
            info.display_name
        ),
    );
    err.can_auto_launch = Some(false);
    err_response(StatusCode::CONFLICT, err)
}

fn admit_target_import(
    state: &WebappState,
    target: WebappTarget,
    validated: ValidatedImportRequest,
) -> Response {
    let request_id = validated.request_id.clone();
    let (job_id, stage) = spawn_import_job(
        state.jobs.clone(),
        state.asset_fetcher.clone(),
        state.core_executor.clone(),
        state.legacy_executor.clone(),
        target,
        validated,
    );
    (
        StatusCode::ACCEPTED,
        Json(ImportAcceptedResponse {
            job_id,
            request_id,
            status: JobStatus::Running,
            stage,
        }),
    )
        .into_response()
}

/// `GET /webapp/v1/jobs/{job_id}`
pub async fn handle_get_job(
    State(state): State<WebappState>,
    Path(job_id): Path<String>,
) -> Response {
    let Some(job) = state.jobs.get(&job_id) else {
        return err_response(
            StatusCode::NOT_FOUND,
            WebappErrorResponse::new("job_not_found", format!("job '{job_id}' was not found")),
        );
    };
    (StatusCode::OK, Json(job.to_response())).into_response()
}

/// `POST /webapp/v1/jobs/{job_id}/resolve`
pub async fn handle_resolve_job(
    State(state): State<WebappState>,
    Path(job_id): Path<String>,
    Json(body): Json<ResolveJobRequest>,
) -> Response {
    if !state.import_enabled {
        return import_not_enabled();
    }
    let policy = match ConflictPolicy::parse_str(&body.conflict_policy) {
        Some(p @ (ConflictPolicy::CloseAndNew | ConflictPolicy::ImportResource)) => p,
        _ => {
            return bad_request(
                "invalid_conflict_policy",
                "conflict_policy must be 'close_and_new' or 'import_resource'",
            );
        }
    };

    let Some(job) = state.jobs.get(&job_id) else {
        return err_response(
            StatusCode::NOT_FOUND,
            WebappErrorResponse::new("job_not_found", format!("job '{job_id}' was not found")),
        );
    };

    if job.status != JobStatus::NeedsAction {
        return err_response(
            StatusCode::CONFLICT,
            WebappErrorResponse::new(
                "job_not_awaiting_action",
                format!("job '{job_id}' is not awaiting conflict resolution"),
            ),
        );
    }

    let (Some(target), Some(staged)) = (job.target.clone(), job.staged_asset.clone()) else {
        return err_response(
            StatusCode::CONFLICT,
            WebappErrorResponse::new(
                "staged_asset_unavailable",
                "job cannot be resumed because its staged asset is no longer available",
            ),
        );
    };

    if !staged.primary_file.is_file() {
        return err_response(
            StatusCode::CONFLICT,
            WebappErrorResponse::new(
                "staged_asset_missing",
                "staged asset file is no longer present on disk",
            ),
        );
    }

    let request_id = job.request_id.clone();
    spawn_resolve_job(
        state.jobs.clone(),
        state.core_executor.clone(),
        job_id.clone(),
        target,
        job.request,
        staged,
        policy,
    );

    (
        StatusCode::ACCEPTED,
        Json(ImportAcceptedResponse {
            job_id,
            request_id,
            status: JobStatus::Running,
            stage: "importing".to_string(),
        }),
    )
        .into_response()
}

/// Combine targets from native Core adapters first, then opt-in legacy bridge
/// strictly for DCCs that have no connected native Core adapter.
async fn collect_combined_targets(state: &WebappState) -> Vec<WebappTarget> {
    let empty = HashSet::new();
    let mut instances = state.core_executor.discover_targets(&empty).await;

    if state.legacy_executor.is_enabled() {
        let mut native_dccs = state.core_executor.connected_native_dccs().await;
        for target in &instances {
            native_dccs.insert(target.dcc_type.clone());
        }
        let legacy = state.legacy_executor.discover_targets(&native_dccs).await;
        instances.extend(legacy);
    }

    instances
}

// The error is the response the handler returns at once.
#[allow(clippy::result_large_err)]
fn validate_import_payload(
    state: &WebappState,
    raw: &Value,
) -> Result<ValidatedImportRequest, Response> {
    let Some(obj) = raw.as_object() else {
        return Err(bad_request(
            "invalid_payload",
            "request body must be a JSON object",
        ));
    };

    for key in obj.keys() {
        if FORBIDDEN_IMPORT_KEYS.contains(&key.as_str()) {
            return Err(bad_request(
                "forbidden_field",
                format!("field '{key}' is not permitted on /webapp/v1/import"),
            ));
        }
        if !ALLOWED_IMPORT_KEYS.contains(&key.as_str()) {
            return Err(bad_request(
                "unknown_field",
                format!("unknown field '{key}'"),
            ));
        }
    }

    let dcc_type = obj
        .get("dcc_type")
        .and_then(Value::as_str)
        .map(normalize_dcc)
        .filter(|s| valid_identifier(s, 64))
        .ok_or_else(|| {
            bad_request(
                "invalid_dcc_type",
                "dcc_type is required and must be a valid identifier",
            )
        })?;

    let format = obj
        .get("format")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| valid_format(s))
        .ok_or_else(|| {
            bad_request(
                "invalid_format",
                "format is required and must be a valid asset format",
            )
        })?;

    let url_raw = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_request("missing_url", "url is required"))?;

    if let Err(err) = state.asset_fetcher.validate_url(url_raw) {
        return Err(bad_request(err.error_code(), err.to_string()));
    }

    let request_id = match obj.get("request_id") {
        None | Some(Value::Null) => Uuid::new_v4().to_string(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(|c| c.is_control())
            {
                return Err(bad_request(
                    "invalid_request_id",
                    "request_id must be 1..=128 printable characters",
                ));
            }
            trimmed.to_string()
        }
        Some(_) => {
            return Err(bad_request(
                "invalid_request_id",
                "request_id must be a string",
            ));
        }
    };

    let instance_id = match obj.get("instance_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::String(_)) => None,
        Some(_) => {
            return Err(bad_request(
                "invalid_instance_id",
                "instance_id must be a string",
            ));
        }
    };

    let name = match obj.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.len() > 128
                || trimmed.contains('/')
                || trimmed.contains('\\')
                || trimmed.contains("..")
                || trimmed.contains('\0')
            {
                return Err(bad_request(
                    "invalid_name",
                    "name must not contain path separators or traversal sequences",
                ));
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(_) => return Err(bad_request("invalid_name", "name must be a string")),
    };

    let animation = match obj.get("animation") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return Err(bad_request(
                "invalid_animation",
                "animation must be a boolean",
            ));
        }
    };

    let frame_rate = match obj.get("frame_rate") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let fps = n
                .as_f64()
                .filter(|f| f.is_finite() && *f > 0.0 && *f <= 240.0);
            match fps {
                Some(v) => Some(v),
                None => {
                    return Err(bad_request(
                        "invalid_frame_rate",
                        "frame_rate must be a finite number in (0, 240]",
                    ));
                }
            }
        }
        Some(_) => {
            return Err(bad_request(
                "invalid_frame_rate",
                "frame_rate must be a number",
            ));
        }
    };

    let sim_ready = match obj.get("sim_ready") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(Value::Bool(*b)),
        Some(Value::Object(map)) => {
            if map.len() > 32
                || serde_json::to_string(map)
                    .map(|s| s.len() > 4096)
                    .unwrap_or(true)
            {
                return Err(bad_request(
                    "invalid_sim_ready",
                    "sim_ready object exceeds maximum allowed size",
                ));
            }
            Some(Value::Object(map.clone()))
        }
        Some(_) => {
            return Err(bad_request(
                "invalid_sim_ready",
                "sim_ready must be a boolean or object",
            ));
        }
    };

    let conflict_policy = match obj.get("conflict_policy") {
        None | Some(Value::Null) => ConflictPolicy::Ask,
        Some(Value::String(s)) => ConflictPolicy::parse_str(s).ok_or_else(|| {
            bad_request(
                "invalid_conflict_policy",
                "conflict_policy must be 'ask', 'close_and_new', or 'import_resource'",
            )
        })?,
        Some(_) => {
            return Err(bad_request(
                "invalid_conflict_policy",
                "conflict_policy must be a string",
            ));
        }
    };

    let auto_launch_confirmed = match obj.get("auto_launch_confirmed") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(bad_request(
                "invalid_auto_launch_confirmed",
                "auto_launch_confirmed must be a boolean",
            ));
        }
    };

    Ok(ValidatedImportRequest {
        request_id,
        dcc_type,
        instance_id,
        url: url_raw.to_string(),
        format,
        name,
        animation,
        frame_rate,
        sim_ready,
        conflict_policy,
        auto_launch_confirmed,
    })
}

fn valid_identifier(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_format(value: &str) -> bool {
    !value.is_empty() && value.len() <= 16 && value.bytes().all(|b| b.is_ascii_alphanumeric())
}
