//! Gateway update-version-check and download endpoints.
//!
//! These endpoints let CLI and server binaries query the gateway for
//! available updates through a version manifest hosted at a configurable URL.

use serde::Deserialize;

use super::*;
#[cfg(feature = "self-update")]
use crate::gateway::update_manifest::{UpdateManifest, fetch_update_manifest};

// ── Error responses ──────────────────────────────────────────────────────────

fn not_configured() -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "status": "not_configured",
            "error": "update_manifest_url_not_configured",
            "message": "Update manifest URL is not configured for this gateway.",
            "hint": "Set MESHY_DCC_UPDATE_MANIFEST_URL or configure update_manifest_url on the gateway.",
            "update_available": false,
        })),
    )
}

#[cfg(feature = "self-update")]
fn not_found(binary: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "status": "binary_not_found",
            "error": "binary_not_found",
            "message": format!("Binary '{binary}' was not found in the update manifest."),
            "binary_name": binary,
            "update_available": false,
        })),
    )
}

#[cfg(feature = "self-update")]
fn invalid_manifest(binary: &str, message: impl Into<String>) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({
            "status": "manifest_error",
            "error": "invalid_update_manifest",
            "message": message.into(),
            "binary_name": binary,
            "update_available": false,
        })),
    )
}

// ── Query params ─────────────────────────────────────────────────────────────

#[cfg_attr(not(feature = "self-update"), allow(dead_code))]
#[derive(Debug, Deserialize)]
pub(crate) struct CheckQuery {
    pub(crate) binary: Option<String>,
    pub(crate) current_version: Option<String>,
}

// ── Handlers ─────────────────────────────────────────────────────────────────

/// Evaluate one binary against a fetched update manifest.
///
/// Shared by `GET /v1/update/check` and the in-process `POST /admin/api/update`
/// handler so both enforce identical version comparison and digest validation.
#[cfg(feature = "self-update")]
pub(crate) fn evaluate_manifest_entry(
    manifest: &UpdateManifest,
    binary_name: &str,
    current_version: &str,
) -> Result<meshy_dcc_updater::UpdateInfo, (StatusCode, Value)> {
    let Some(entry) = manifest.get(binary_name) else {
        let (status, Json(body)) = not_found(binary_name);
        return Err((status, body));
    };

    let update_available = is_newer_version(&entry.version, current_version);
    let verified_asset = if update_available {
        match entry.require_asset(binary_name) {
            Ok(asset) => Some(asset),
            Err(error) => {
                let (status, Json(body)) = invalid_manifest(binary_name, error.to_string());
                return Err((status, body));
            }
        }
    } else {
        None
    };

    Ok(meshy_dcc_updater::UpdateInfo {
        update_available,
        current_version: current_version.to_string(),
        latest_version: entry.version.clone(),
        download_url: verified_asset.as_ref().map(|asset| asset.url.to_string()),
        sha256: verified_asset
            .as_ref()
            .map(|asset| asset.sha256.as_str().to_string()),
        mirrors: verified_asset
            .as_ref()
            .map_or_else(Vec::new, |asset| asset.mirrors.to_vec()),
        release_notes: entry.release_notes.clone(),
    })
}

/// `GET /v1/update/check?binary={name}&current_version={ver}`
///
/// Checks whether a newer version is available for the given binary.
/// Returns the latest version info if the manifest is accessible.
#[cfg(feature = "self-update")]
pub(crate) async fn handle_v1_update_check(
    State(state): State<GatewayState>,
    Query(query): Query<CheckQuery>,
) -> Response {
    let manifest_url = match &state.update_manifest_url {
        Some(url) => url.clone(),
        None => return not_configured().into_response(),
    };

    let binary_name = match &query.binary {
        Some(name) => name.clone(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "status": "bad_request",
                    "error": "missing_binary",
                    "message": "Missing required query parameter: binary.",
                    "update_available": false,
                })),
            )
                .into_response();
        }
    };

    let current_version = query
        .current_version
        .clone()
        .unwrap_or_else(|| "0.0.0".to_string());

    // Fetch the manifest
    let manifest = match fetch_update_manifest(&manifest_url).await {
        Ok(m) => m,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "status": "manifest_error",
                    "error": "failed_to_fetch_update_manifest",
                    "message": e.to_string(),
                    "update_available": false,
                })),
            )
                .into_response();
        }
    };

    let info = match evaluate_manifest_entry(&manifest, &binary_name, &current_version) {
        Ok(info) => info,
        Err((status, body)) => return (status, Json(body)).into_response(),
    };

    let resp = json!({
        "update_available": info.update_available,
        "latest_version": info.latest_version,
        "download_url": info.download_url,
        "mirrors": info.mirrors,
        "sha256": info.sha256,
        "release_notes": info.release_notes,
        "current_version": info.current_version,
    });

    (StatusCode::OK, Json(resp)).into_response()
}

/// `GET /v1/update/download/{binary_name}`
///
/// Returns the download URL for the latest version of the given binary.
#[cfg(feature = "self-update")]
pub(crate) async fn handle_v1_update_download(
    State(state): State<GatewayState>,
    Path(binary_name): Path<String>,
) -> Response {
    let manifest_url = match &state.update_manifest_url {
        Some(url) => url.clone(),
        None => return not_configured().into_response(),
    };

    let manifest = match fetch_update_manifest(&manifest_url).await {
        Ok(m) => m,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "status": "manifest_error",
                    "error": "failed_to_fetch_update_manifest",
                    "message": e.to_string(),
                    "update_available": false,
                })),
            )
                .into_response();
        }
    };

    let entry = match manifest.get(&binary_name) {
        Some(e) => e,
        None => return not_found(&binary_name).into_response(),
    };

    let asset = match entry.require_asset(&binary_name) {
        Ok(asset) => asset,
        Err(error) => return invalid_manifest(&binary_name, error.to_string()).into_response(),
    };

    (
        StatusCode::OK,
        Json(json!({
            "download_url": asset.url,
            "sha256": asset.sha256.as_str(),
            "mirrors": asset.mirrors,
        })),
    )
        .into_response()
}

#[cfg(not(feature = "self-update"))]
pub(crate) async fn handle_v1_update_check(
    State(_state): State<GatewayState>,
    Query(_query): Query<CheckQuery>,
) -> Response {
    not_configured().into_response()
}

#[cfg(not(feature = "self-update"))]
pub(crate) async fn handle_v1_update_download(
    State(_state): State<GatewayState>,
    Path(_binary_name): Path<String>,
) -> Response {
    not_configured().into_response()
}
