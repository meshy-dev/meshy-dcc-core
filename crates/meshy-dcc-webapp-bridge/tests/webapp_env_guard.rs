//! Process-environment tests for `/webapp/v1/*`:
//! - Website imports are enabled by default when `MESHY_DCC_WEBAPP_IMPORT` is
//!   unset and disabled when `MESHY_DCC_WEBAPP_IMPORT=0`.
//! - `MESHY_DCC_GATEWAY_ALLOWED_HOSTS` does not open `/webapp/v1/*` for
//!   non-loopback `Host` headers.
//!
//! Runs in its own integration test binary so mutating process env vars cannot
//! race with other tests.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;

use meshy_dcc_gateway::build_gateway_router;
use meshy_dcc_gateway::extension::mount_loopback_extensions;
use meshy_dcc_gateway::import::testing::{gateway_state, send};
use meshy_dcc_gateway::origin_guard::ALLOWED_HOSTS_ENV;
use meshy_dcc_webapp_bridge::{
    IMPORT_NOT_ENABLED, IMPORT_NOT_ENABLED_MESSAGE, WEBAPP_IMPORT_ENV, WebappBridge,
};

#[tokio::test]
async fn webapp_import_default_on_disable_flag_and_host_allowlist_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());

    // 1. Unset MESHY_DCC_WEBAPP_IMPORT -> enabled by default.
    // SAFETY: sole test in this integration test binary.
    unsafe {
        std::env::remove_var(WEBAPP_IMPORT_ENV);
    }
    let enabled_app = mount_loopback_extensions(
        build_gateway_router(gs.clone()),
        &gs,
        &[Arc::new(WebappBridge::from_env())],
    );
    let (status, error) = send(
        &enabled_app,
        Method::POST,
        "/webapp/v1/import",
        Some(&json!({"dcc_type": "blender"})),
    )
    .await;
    // Reaches payload validation (`missing_ticket`), not `import_not_enabled`.
    assert_eq!(status, 400, "{error}");
    assert_eq!(error["code"], "missing_ticket", "{error}");

    // 2. MESHY_DCC_WEBAPP_IMPORT=0 -> disabled with clear message.
    // SAFETY: sole test in this integration test binary.
    unsafe {
        std::env::set_var(WEBAPP_IMPORT_ENV, "0");
    }
    let disabled_app = mount_loopback_extensions(
        build_gateway_router(gs.clone()),
        &gs,
        &[Arc::new(WebappBridge::from_env())],
    );
    let (status, error) = send(
        &disabled_app,
        Method::POST,
        "/webapp/v1/import",
        Some(&json!({"dcc_type": "blender"})),
    )
    .await;
    assert_eq!(status, 403, "{error}");
    assert_eq!(error["code"], IMPORT_NOT_ENABLED, "{error}");
    assert_eq!(error["message"], IMPORT_NOT_ENABLED_MESSAGE, "{error}");
    assert_eq!(error["legacy_fallback"], true, "{error}");

    // 3. MESHY_DCC_GATEWAY_ALLOWED_HOSTS MUST NOT permit a non-loopback Host
    //    on `/webapp/v1/*`, and no CORS headers may be emitted on refusal.
    // SAFETY: sole test in this integration test binary.
    unsafe {
        std::env::remove_var(WEBAPP_IMPORT_ENV);
        std::env::set_var(ALLOWED_HOSTS_ENV, "rebind.example.test");
    }
    let req = Request::builder()
        .method(Method::GET)
        .uri("/webapp/v1/status")
        .header(header::HOST, "rebind.example.test:19765")
        .header(header::ORIGIN, "https://www.meshy.ai")
        .body(Body::empty())
        .unwrap();
    let resp = enabled_app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    // SAFETY: sole test in this integration test binary.
    unsafe {
        std::env::remove_var(ALLOWED_HOSTS_ENV);
    }
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "host_not_allowed", "{body}");
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    assert!(
        headers
            .get("access-control-allow-private-network")
            .is_none()
    );
}
