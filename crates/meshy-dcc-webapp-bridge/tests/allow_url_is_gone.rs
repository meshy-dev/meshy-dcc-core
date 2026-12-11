//! `MESHY_DCC_WEBAPP_ALLOW_URL` no longer lets `/webapp/v1/import` take a
//! download URL: the website sends import tickets only, in every
//! environment. A test binary of its own, as it sets the variable.

use std::sync::Arc;

use axum::http::Method;
use serde_json::json;

use meshy_dcc_gateway::build_gateway_router;
use meshy_dcc_gateway::extension::mount_loopback_extensions;
use meshy_dcc_gateway::import::testing::{gateway_state, send};
use meshy_dcc_webapp_bridge::WebappBridge;

#[tokio::test]
async fn the_url_exception_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: the only test in this binary; nothing else reads the
    // environment while it is set.
    unsafe {
        std::env::set_var("MESHY_DCC_WEBAPP_ALLOW_URL", "1");
        std::env::set_var("MESHY_DCC_WEBAPP_IMPORT", "1");
    }
    let gs = gateway_state(dir.path());
    let bridge = WebappBridge::from_env();
    let app = mount_loopback_extensions(build_gateway_router(gs.clone()), &gs, &[Arc::new(bridge)]);

    for body in [
        json!({"dcc_type": "blender", "url": "https://assets.meshy.ai/model.glb", "format": "glb"}),
        json!({"dcc_type": "blender", "url": "https://assets.meshy.ai/model.glb"}),
    ] {
        let (status, error) = send(&app, Method::POST, "/webapp/v1/import", Some(&body)).await;
        assert_eq!(status, 400, "{error}");
        assert_eq!(error["code"], "forbidden_field", "{error}");
        assert_eq!(error["legacy_fallback"], false, "{error}");
    }
}
