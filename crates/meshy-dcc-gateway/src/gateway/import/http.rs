//! HTTP routes of the import service, shared by every surface that mounts it.
//!
//! [`import_routes`] serves `GET /targets`, `POST /import`, `GET /jobs/{job_id}`
//! and `POST /jobs/{job_id}/resolve` with the same request and response shapes
//! wherever they are nested. A surface adds its own access rules as layers and
//! may pass an [`ImportGate`] that refuses new imports and resolutions.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing};
use serde_json::Value;

use super::service::{ImportRejection, ImportService};
use super::types::ResolveJobRequest;

/// Largest JSON body the import routes accept (1 MiB).
pub const IMPORT_JSON_BODY_LIMIT: usize = 1024 * 1024;

/// The request body limit for the import routes on a gateway whose general
/// limit is `body_max_bytes`: that limit, kept between 16 KiB and
/// [`IMPORT_JSON_BODY_LIMIT`]. Every surface that mounts the routes applies it.
#[must_use]
pub fn import_body_limit(body_max_bytes: usize) -> usize {
    body_max_bytes.clamp(16 * 1024, IMPORT_JSON_BODY_LIMIT)
}

/// Checked before an import or resolution starts, after its JSON body is
/// read; `Some(response)` refuses the request with that response.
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

async fn handle_targets(State(state): State<RouteState>) -> Response {
    Json(state.service.targets().await).into_response()
}

async fn handle_import(State(state): State<RouteState>, Json(raw): Json<Value>) -> Response {
    if let Some(refused) = state.gate() {
        return refused;
    }
    match state.service.submit(&raw, &state.surface).await {
        Ok(accepted) => (axum::http::StatusCode::ACCEPTED, Json(accepted)).into_response(),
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
    Json(body): Json<ResolveJobRequest>,
) -> Response {
    if let Some(refused) = state.gate() {
        return refused;
    }
    match state.service.resolve(&job_id, &body.conflict_policy) {
        Ok(accepted) => (axum::http::StatusCode::ACCEPTED, Json(accepted)).into_response(),
        Err(err) => rejection(err),
    }
}
