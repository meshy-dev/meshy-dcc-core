//! `POST /webapp/v1/import`, `GET /webapp/v1/jobs/{job_id}` and
//! `POST /webapp/v1/jobs/{job_id}/cancel`: the website's own request and
//! response shapes over the gateway's import service.
//!
//! The website sends only an import ticket and a target; the format, the
//! animation and what to do when a project is open are not its to choose.
//! Its imports are non-interactive: nobody answers a connector's question
//! during them, so they never wait for one. Every error these routes answer
//! says whether the website should send the model through its older Send To
//! plugin instead (`legacy_fallback`); that choice exists only here, never in
//! the import service or on the management page. Answers from outside the
//! routes (an unknown path or method, a body over the size limit) are not
//! this shape.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing};
use serde::Serialize;
use serde_json::Value;

use meshy_dcc_gateway::import::{
    CandidateInstance, HOST_RESTART_REQUIRED, ImportAcceptedResponse, ImportArrival,
    ImportDiagnostics, ImportErrorResponse, ImportRejection, ImportService, JobStatus,
    JobStatusResponse, PrivateValue, json_object,
};

use crate::diagnostics::{adapter_version, diagnose, host_version};
use crate::status::DccInstance;
use crate::{IMPORT_NOT_ENABLED, IMPORT_NOT_ENABLED_MESSAGE};

/// The fields of `POST /webapp/v1/import`.
const IMPORT_FIELDS: &[&str] = &[
    "request_id",
    "dcc_type",
    "instance_id",
    "ticket",
    "name",
    "auto_launch_confirmed",
];

/// Fields that would name a file, an address or code to run instead of a
/// ticket: refused as `forbidden_field` in every environment.
const FORBIDDEN_FIELDS: &[&str] = &[
    "url",
    "tool",
    "tool_slug",
    "path",
    "local_path",
    "file_path",
    "script",
    "code",
    "command",
    "arguments",
];

/// The error codes after which the website sends the model through its
/// older Send To plugin: Meshy DCC did not touch the DCC, and cannot import
/// into it now.
pub const LEGACY_FALLBACK_CODES: [&str; 6] = [
    IMPORT_NOT_ENABLED,
    "adapter_not_installed",
    "adapter_upgrade_required",
    "adapter_capability_invalid",
    "core_upgrade_required",
    HOST_RESTART_REQUIRED,
];

/// Whether the website falls back to its older Send To plugin after `code`.
#[must_use]
pub fn legacy_fallback(code: &str) -> bool {
    LEGACY_FALLBACK_CODES.contains(&code)
}

/// The error body of the `/webapp/v1` routes, and of the origin check in
/// front of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WebappError {
    pub status: &'static str,
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub legacy_fallback: bool,
    /// `ambiguous_instance`: the instances to choose from, as `/status`
    /// lists them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<DccInstance>>,
    /// `host_not_running`: whether Meshy DCC can start the DCC.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_auto_launch: Option<bool>,
    /// The command that installs or upgrades the connector.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// The host version of the instance the request picked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_version: Option<String>,
    /// The connector version of the instance the request picked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_version: Option<String>,
}

impl WebappError {
    /// An error with `code` and nothing else.
    #[must_use]
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        ImportErrorResponse::new(code, message).into()
    }
}

impl From<ImportErrorResponse> for WebappError {
    fn from(error: ImportErrorResponse) -> Self {
        let (host_version, adapter_version) = versions(error.diagnostics.as_ref());
        Self {
            status: "error",
            legacy_fallback: legacy_fallback(&error.code),
            code: error.code,
            message: error.message,
            retryable: error.retryable,
            candidates: error
                .candidates
                .map(|candidates| candidates.iter().map(DccInstance::from).collect()),
            can_auto_launch: error.can_auto_launch,
            command: error.command,
            host_version,
            adapter_version,
        }
    }
}

/// The target's host and connector versions, as the website takes them.
fn versions(diagnostics: Option<&ImportDiagnostics>) -> (Option<String>, Option<String>) {
    let Some(diagnostics) = diagnostics else {
        return (None, None);
    };
    (
        diagnostics.host_version.as_deref().and_then(host_version),
        diagnostics
            .adapter_version
            .as_deref()
            .and_then(adapter_version),
    )
}

impl From<&CandidateInstance> for DccInstance {
    fn from(candidate: &CandidateInstance) -> Self {
        Self {
            instance_id: candidate.instance_id.clone(),
            instance_short: candidate.instance_short.clone(),
            display_name: candidate.display_name.clone(),
            host_version: candidate.host_version.clone(),
            adapter_version: candidate
                .adapter_version
                .as_deref()
                .and_then(adapter_version),
            accepts_multiple_animations: candidate.accepts_multiple_animations,
            status: candidate.status.clone(),
        }
    }
}

/// A job's state as the website sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebappJobStatus {
    Running,
    Ok,
    Error,
}

impl From<JobStatus> for WebappJobStatus {
    fn from(status: JobStatus) -> Self {
        match status {
            // A website job never waits for a decision; were one to, it has
            // not ended.
            JobStatus::Running | JobStatus::NeedsAction => Self::Running,
            JobStatus::Ok => Self::Ok,
            JobStatus::Error => Self::Error,
        }
    }
}

/// `202 Accepted` on `POST /webapp/v1/import`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WebappAccepted {
    pub job_id: String,
    pub request_id: String,
    pub status: WebappJobStatus,
    pub stage: String,
}

impl From<ImportAcceptedResponse> for WebappAccepted {
    fn from(accepted: ImportAcceptedResponse) -> Self {
        Self {
            job_id: accepted.job_id,
            request_id: accepted.request_id,
            status: accepted.status.into(),
            stage: accepted.stage,
        }
    }
}

/// A job, on `GET /webapp/v1/jobs/{job_id}` and
/// `POST /webapp/v1/jobs/{job_id}/cancel`. Never holds the ticket or the
/// address it was redeemed for.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WebappJob {
    pub job_id: String,
    pub request_id: String,
    pub status: WebappJobStatus,
    pub stage: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_issue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    /// Set on every error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_fallback: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readback: Option<PrivateValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_formats: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_formats: Option<Vec<String>>,
    /// The target's host version, once the job has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_version: Option<String>,
    /// The target's connector version, once the job has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_version: Option<String>,
}

impl From<JobStatusResponse> for WebappJob {
    fn from(mut job: JobStatusResponse) -> Self {
        let status = WebappJobStatus::from(job.status);
        let ended_with_error = status == WebappJobStatus::Error;
        let (host_version, adapter_version) = versions(job.diagnostics.as_ref());
        if ended_with_error && let Some(code) = job.code.clone() {
            diagnose_failure(&mut job, &code);
        }
        Self {
            job_id: job.job_id,
            request_id: job.request_id,
            status,
            stage: job.stage,
            duration_ms: job.duration_ms,
            instance_id: job.instance_id,
            account_issue: job.account_issue,
            format: job.format,
            legacy_fallback: ended_with_error
                .then(|| job.code.as_deref().is_some_and(legacy_fallback)),
            retryable: if ended_with_error {
                Some(job.retryable.unwrap_or(false))
            } else {
                None
            },
            code: job.code.filter(|_| ended_with_error),
            message: job.message,
            details: job.details.filter(|_| ended_with_error),
            readback: job.readback,
            command: job.command,
            supported_formats: job.supported_formats,
            available_formats: job.available_formats,
            host_version,
            adapter_version,
        }
    }
}

/// Add the structured diagnostics of a job that failed with `code` to its
/// `details`: `raw_error` and `exception_type`. An empty import becomes
/// `readback_empty`.
fn diagnose_failure(job: &mut JobStatusResponse, code: &str) {
    let diagnosis = diagnose(
        code,
        &job.stage,
        job.details.as_ref(),
        job.diagnostics.as_ref(),
    );
    if let Some((code, message)) = diagnosis.code {
        job.code = Some(code.to_string());
        job.message = Some(message.to_string());
        job.retryable = Some(false);
    }
    let added = [
        ("raw_error", diagnosis.raw_error),
        ("exception_type", diagnosis.exception_type),
    ];
    for (key, value) in added {
        let Some(value) = value else { continue };
        let details = job
            .details
            .get_or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(details) = details.as_object_mut() {
            details.insert(key.to_string(), Value::String(value));
        }
    }
}

#[derive(Clone)]
struct ApiState {
    service: ImportService,
    import_enabled: bool,
}

/// `POST /import`, `GET /jobs/{job_id}` and `POST /jobs/{job_id}/cancel` on
/// `service`, which submits non-interactive, ticket-only imports. New imports
/// are refused while website imports are off; jobs can still be read and
/// cancelled.
pub(crate) fn routes<S>(service: ImportService, import_enabled: bool) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/import", routing::post(handle_import))
        .route("/jobs/{job_id}", routing::get(handle_job))
        .route("/jobs/{job_id}/cancel", routing::post(handle_cancel))
        .with_state(ApiState {
            service,
            import_enabled,
        })
}

pub(crate) fn error_response(status: StatusCode, error: WebappError) -> Response {
    (status, Json(error)).into_response()
}

fn rejection(rejection: ImportRejection) -> Response {
    error_response(rejection.status, (*rejection.body).into())
}

/// The response while website imports are off.
pub(crate) fn import_not_enabled() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        WebappError::new(IMPORT_NOT_ENABLED, IMPORT_NOT_ENABLED_MESSAGE),
    )
}

/// A field name an error message may repeat: short and plain, so it is
/// never a ticket or other secret sent as a key.
fn shown_field(key: &str) -> Option<&str> {
    let mut bytes = key.bytes();
    let plain = key.len() <= 32
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    plain.then_some(key)
}

/// `POST /webapp/v1/import`. In order: the website import switch, the body
/// (its own fields only), the request ID, then the target instance. The
/// account is not checked here: the job waits for one if it has to.
async fn handle_import(
    State(state): State<ApiState>,
    ImportArrival(received_at): ImportArrival,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.import_enabled {
        crate::usage::refused("", IMPORT_NOT_ENABLED, received_at);
        return import_not_enabled();
    }
    let object = match json_object(&headers, &body) {
        Ok(object) => object,
        Err(_) => {
            crate::usage::refused("", "invalid_payload", received_at);
            return error_response(
                StatusCode::BAD_REQUEST,
                WebappError::new(
                    "invalid_payload",
                    "the body must be a JSON object sent as Content-Type: application/json",
                ),
            );
        }
    };
    let dcc = object
        .get("dcc_type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(key) = object
        .keys()
        .find(|key| FORBIDDEN_FIELDS.contains(&key.as_str()))
    {
        crate::usage::refused(dcc, "forbidden_field", received_at);
        return error_response(
            StatusCode::BAD_REQUEST,
            WebappError::new(
                "forbidden_field",
                format!("field '{key}' is not permitted; send an import ticket"),
            ),
        );
    }
    if let Some(key) = object
        .keys()
        .find(|key| !IMPORT_FIELDS.contains(&key.as_str()))
    {
        crate::usage::refused(dcc, "unknown_field", received_at);
        let message = shown_field(key).map_or_else(
            || "unknown field".to_string(),
            |key| format!("unknown field '{key}'"),
        );
        return error_response(
            StatusCode::BAD_REQUEST,
            WebappError::new("unknown_field", message),
        );
    }
    match state
        .service
        .submit_at(
            &Value::Object(object),
            crate::WEBAPP_MOUNT_PREFIX,
            received_at,
        )
        .await
    {
        Ok(accepted) => {
            (StatusCode::ACCEPTED, Json(WebappAccepted::from(accepted))).into_response()
        }
        Err(refused) => rejection(refused),
    }
}

/// `GET /webapp/v1/jobs/{job_id}`: answers from memory at once.
async fn handle_job(State(state): State<ApiState>, Path(job_id): Path<String>) -> Response {
    match state.service.job(&job_id) {
        Ok(job) => Json(WebappJob::from(job)).into_response(),
        Err(refused) => rejection(refused),
    }
}

/// `POST /webapp/v1/jobs/{job_id}/cancel` with an empty body or `{}`:
/// answers at once, also while website imports are off.
async fn handle_cancel(
    State(state): State<ApiState>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let empty =
        body.is_empty() || json_object(&headers, &body).is_ok_and(|object| object.is_empty());
    if !empty {
        return error_response(
            StatusCode::BAD_REQUEST,
            WebappError::new("invalid_payload", "the body must be empty or {}"),
        );
    }
    match state.service.cancel(&job_id) {
        Ok(job) => Json(WebappJob::from(job)).into_response(),
        Err(refused) => rejection(refused),
    }
}
