//! HTTP routes of the import service, shared by every surface that mounts it.
//!
//! [`import_routes`] serves `GET /targets`, `POST /import`, `GET /jobs/{job_id}`
//! and `POST /jobs/{job_id}/resolve` with the same request and response shapes
//! wherever they are nested. A surface adds its own access rules as layers and
//! may pass an [`ImportGate`] that refuses new imports and resolutions.
//! [`import_cancel_routes`] adds `POST /jobs/{job_id}/cancel` where a surface
//! offers cancelling.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing};
use serde_json::Value;

use super::scrub::scrub_message;
use super::service::{ImportRejection, ImportService, ResolveOutcome};

/// Largest JSON body the import routes accept (1 MiB).
pub const IMPORT_JSON_BODY_LIMIT: usize = 1024 * 1024;

/// The request body limit for the import routes on a gateway whose general
/// limit is `body_max_bytes`: that limit, kept between 16 KiB and
/// [`IMPORT_JSON_BODY_LIMIT`]. Every surface that mounts the routes applies it.
#[must_use]
pub fn import_body_limit(body_max_bytes: usize) -> usize {
    body_max_bytes.clamp(16 * 1024, IMPORT_JSON_BODY_LIMIT)
}

/// Checked before an import or resolution is read; `Some(response)` refuses
/// the request with that response.
pub type ImportGate = Arc<dyn Fn() -> Option<Response> + Send + Sync>;

#[derive(Clone)]
struct RouteState {
    service: ImportService,
    surface: Arc<str>,
    gate: Option<ImportGate>,
}

impl RouteState {
    fn gate(&self) -> Option<Response> {
        self.gate.as_ref().and_then(|gate| gate())
    }
}

/// The import routes, to be nested at `surface` (e.g. `"/admin/api/imports"`),
/// which error messages name.
pub fn import_routes<S>(
    service: ImportService,
    surface: &str,
    gate: Option<ImportGate>,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/targets", routing::get(handle_targets))
        .route("/import", routing::post(handle_import))
        .route("/jobs/{job_id}", routing::get(handle_get_job))
        .route("/jobs/{job_id}/resolve", routing::post(handle_resolve_job))
        .with_state(RouteState {
            service,
            surface: Arc::from(surface),
            gate,
        })
}

fn rejection(err: ImportRejection) -> Response {
    (err.status, Json(err.body)).into_response()
}

/// The JSON object in a request body, or a `400 invalid_payload` (the body
/// is not `application/json`, not JSON, or not an object).
///
/// # Errors
///
/// The `400 invalid_payload` response to return.
// The error is the response the handler returns at once.
#[allow(clippy::result_large_err)]
pub fn json_object(
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<serde_json::Map<String, Value>, Response> {
    let json_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| {
            let mime = mime.trim().to_ascii_lowercase();
            mime == "application/json"
                || (mime.starts_with("application/") && mime.ends_with("+json"))
        });
    let invalid =
        |message: &str| rejection(ImportRejection::bad_request("invalid_payload", message));
    if !json_type {
        return Err(invalid(
            "the body must be sent as Content-Type: application/json",
        ));
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(invalid("the body must be a JSON object")),
        Err(_) => Err(invalid("the body is not valid JSON")),
    }
}

async fn handle_targets(State(state): State<RouteState>) -> Response {
    Json(state.service.targets().await).into_response()
}

/// Capture the UTC arrival time before buffering a potentially slow body.
#[derive(Clone, Copy)]
pub struct ImportArrival(pub std::time::SystemTime);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ImportArrival {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<Self>()
                .map_or_else(std::time::SystemTime::now, |at| at.0),
        ))
    }
}

async fn handle_import(
    State(state): State<RouteState>,
    ImportArrival(received_at): ImportArrival,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(refused) = state.gate() {
        return refused;
    }
    let raw = match json_object(&headers, &body) {
        Ok(object) => Value::Object(object),
        Err(response) => return response,
    };
    // The management page posts with Origin. Other local programs can
    // use this same endpoint for URL imports, outside the page's counts.
    let mut service = state.service;
    if raw.get("ticket").is_some() || headers.contains_key(header::ORIGIN) {
        service = service.with_observer(super::service::notify_local);
    }
    match service.submit_at(&raw, &state.surface, received_at).await {
        Ok(accepted) => (StatusCode::ACCEPTED, Json(accepted)).into_response(),
        Err(err) => rejection(err),
    }
}

async fn handle_get_job(State(state): State<RouteState>, Path(job_id): Path<String>) -> Response {
    match state.service.job(&job_id) {
        Ok(job) => Json(job).into_response(),
        Err(err) => rejection(err),
    }
}

async fn handle_resolve_job(
    State(state): State<RouteState>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Refused before the job is looked up: the job is left as it is.
    if let Some(refused) = state.gate() {
        return refused;
    }
    let object = match json_object(&headers, &body) {
        Ok(object) => object,
        Err(response) => return response,
    };
    if let Some(key) = object.keys().find(|key| key.as_str() != "conflict_policy") {
        let shown: String = key.chars().take(64).collect();
        return rejection(ImportRejection::bad_request(
            "unknown_field",
            format!("unknown field '{}'", scrub_message(&shown)),
        ));
    }
    let Some(policy) = object.get("conflict_policy").and_then(Value::as_str) else {
        return rejection(ImportRejection::bad_request(
            "invalid_conflict_policy",
            "conflict_policy is required",
        ));
    };
    match state.service.resolve(&job_id, policy) {
        Ok(ResolveOutcome::Resumed(accepted)) => {
            (StatusCode::ACCEPTED, Json(accepted)).into_response()
        }
        Ok(ResolveOutcome::Cancelled(job)) => (StatusCode::OK, Json(job)).into_response(),
        Err(err) => rejection(err),
    }
}

/// The route that cancels a job, `POST /jobs/{job_id}/cancel`, to be nested
/// at `surface` next to [`import_routes`]. The body is empty or `{}`.
/// A surface that turned new imports off can still cancel the ones under way.
pub fn import_cancel_routes<S>(service: ImportService, surface: &str) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/jobs/{job_id}/cancel", routing::post(handle_cancel_job))
        .with_state(RouteState {
            service,
            surface: Arc::from(surface),
            gate: None,
        })
}

async fn handle_cancel_job(
    State(state): State<RouteState>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !body.is_empty() {
        match json_object(&headers, &body) {
            Ok(object) if object.is_empty() => {}
            Ok(_) => {
                return rejection(ImportRejection::bad_request(
                    "invalid_payload",
                    "the body must be empty or {}",
                ));
            }
            Err(response) => return response,
        }
    }
    match state.service.cancel(&job_id) {
        Ok(job) => Json(job).into_response(),
        Err(err) => rejection(err),
    }
}
