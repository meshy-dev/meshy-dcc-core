//! `account_connected` on `/webapp/v1/status` never counts `MESHY_API_KEY`:
//! only a Meshy sign-in in the credential file connects the account. A test
//! binary of its own, as it sets the variable.

use std::sync::Arc;

use axum::http::Method;

use meshy_dcc_gateway::account::{AccountConfig, GatewayAccount};
use meshy_dcc_gateway::build_gateway_router;
use meshy_dcc_gateway::extension::mount_loopback_extensions;
use meshy_dcc_gateway::import::testing::{gateway_state, send};
use meshy_dcc_webapp_bridge::WebappBridge;

#[tokio::test]
async fn an_api_key_does_not_connect_the_account() {
    let dir = tempfile::tempdir().unwrap();
    let creds = tempfile::tempdir().unwrap();
    // SAFETY: the only test in this binary; nothing else reads the
    // environment while it is set.
    unsafe { std::env::set_var("MESHY_API_KEY", "msy_0123456789abcdefghij") };
    let gs = gateway_state(dir.path());
    // The account would use the key for Hosted MCP calls.
    let account = GatewayAccount::new(AccountConfig {
        token_store_dir: Some(creds.path().to_path_buf()),
        disable_env_api_key: false,
        ..AccountConfig::default()
    });
    assert!(account.token_store().status(true).unwrap().signed_in);
    let bridge = WebappBridge::new(true).with_account(account);
    let app = mount_loopback_extensions(build_gateway_router(gs.clone()), &gs, &[Arc::new(bridge)]);

    let (status, body) = send(&app, Method::GET, "/webapp/v1/status", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["account_connected"], false, "{body}");
    assert!(!body.to_string().contains("msy_"), "{body}");
}
