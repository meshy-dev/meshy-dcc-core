//! The gateway account: the status view and the shared sign-in table,
//! against a local mock of Meshy's token endpoint.

use std::time::Instant;

use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use meshy_dcc_cloud::{OAUTH_CLIENT_ID, ReauthMarker, StoredCredentials};
use serde_json::json;
use tokio::net::TcpListener;

use super::*;

const USER: &str = "3f2c9d0e-8a7b-4c1d-9e2f-3a4b5c6d7e8f";

async fn token_endpoint() -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/openapi/oauth/token",
        post(|| async {
            (
                StatusCode::OK,
                Json(json!({
                    "access_token": "access-1",
                    "refresh_token": "refresh-1",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "user_id": USER
                })),
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, server)
}

fn account_at(dir: &Path, issuer: &str) -> GatewayAccount {
    GatewayAccount::new(AccountConfig {
        token_store_dir: Some(dir.to_path_buf()),
        oauth_issuer_override: Some(issuer.to_string()),
        mcp_url_override: Some(format!("{issuer}/mcp")),
        disable_env_api_key: true,
        ..Default::default()
    })
}

fn credentials(region: Region, user_id: Option<&str>) -> StoredCredentials {
    StoredCredentials {
        region,
        issuer: "https://api.meshy.ai".to_string(),
        mcp_resource: "https://mcp.meshy.ai/mcp".to_string(),
        client_id: OAUTH_CLIENT_ID.to_string(),
        access_token: "access-0".to_string(),
        refresh_token: Some("refresh-0".to_string()),
        token_type: "Bearer".to_string(),
        scope: None,
        // An expired access token still counts as signed in.
        expires_at: 1,
        generation: 1,
        updated_at: 1,
        user_id: user_id.map(str::to_string),
        token_endpoint: None,
        sign_in_id: None,
        refresh_failed_at: None,
    }
}

async fn callback(params: &LinkParams, pairs: &[(&str, &str)]) -> u16 {
    let mut url = url::Url::parse(&params.redirect_uri).unwrap();
    url.query_pairs_mut().append_pair("state", &params.state);
    for (key, value) in pairs {
        url.query_pairs_mut().append_pair(key, value);
    }
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(url)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// Poll `view` until `done` (the callback reports after its page is sent).
async fn wait_for(account: &GatewayAccount, done: impl Fn(&AccountView) -> bool) -> AccountView {
    let started = Instant::now();
    loop {
        let view = account.view();
        if done(&view) || started.elapsed() > Duration::from_secs(5) {
            return view;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn the_view_reads_only_the_credential_file() {
    let dir = tempfile::tempdir().unwrap();
    let account = account_at(dir.path(), "http://127.0.0.1:9");
    let store = account.token_store();

    let view = account.view();
    assert_eq!(view.state, AccountState::SignedOut);
    assert_eq!(view.region, None);
    assert_eq!(
        serde_json::to_value(&view).unwrap(),
        json!({"state": "signed_out", "link_pending": false})
    );

    // Credentials without a user ID (written before 0.3.1).
    store.save(&credentials(Region::Cn, None)).unwrap();
    let view = account.view();
    assert_eq!(view.state, AccountState::SignedIn);
    assert_eq!(view.region, Some(Region::Cn));

    // The view never identifies the user, not even by a hash.
    store
        .save(&credentials(Region::Global, Some(USER)))
        .unwrap();
    assert_eq!(
        serde_json::to_value(account.view()).unwrap(),
        json!({"state": "signed_in", "region": "global", "link_pending": false})
    );
    assert!(!format!("{:?}", account.view()).contains(USER));

    // An unreadable file is signed out.
    std::fs::write(store.auth_path(), b"{").unwrap();
    assert_eq!(account.view().state, AccountState::SignedOut);
}

#[tokio::test]
async fn the_reauth_marker_is_its_own_state() {
    let dir = tempfile::tempdir().unwrap();
    let account = account_at(dir.path(), "http://127.0.0.1:9");
    let store = account.token_store();
    // The marker as a refused refresh leaves it.
    std::fs::create_dir_all(dir.path()).unwrap();
    std::fs::write(
        store.auth_path(),
        serde_json::to_vec(&ReauthMarker {
            reauth_required: true,
            region: Region::Cn,
            user_id: Some(USER.to_string()),
            generation: 4,
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(account.view()).unwrap(),
        json!({"state": "reauth_required", "region": "cn", "link_pending": false})
    );
}

/// Whether the sign-in can make calls: signed out, signed in, or "sign in
/// again" for the reauth marker, and for an access token that is due with a
/// failed refresh or nothing to renew it. The view keeps reporting the last
/// two as signed in; the usable view, the connect page's, does not.
#[test]
fn the_usable_state_asks_for_a_new_sign_in_when_the_tokens_cannot_be_renewed() {
    let now = 1_000_000;
    let dir = tempfile::tempdir().unwrap();
    let account = account_at(dir.path(), "http://127.0.0.1:9");
    let store = account.token_store();
    let usable = |now| account.sign_in_states_at(now).0;
    let states = |stored, usable| SignInStates { stored, usable };
    assert_eq!(
        usable(now),
        states(AccountState::SignedOut, AccountState::SignedOut)
    );

    // Expired, with a refresh token: renewed on the next call.
    let expired = StoredCredentials {
        expires_at: now - 60,
        ..credentials(Region::Global, Some(USER))
    };
    store.save(&expired).unwrap();
    assert_eq!(
        usable(now),
        states(AccountState::SignedIn, AccountState::SignedIn)
    );
    assert_eq!(account.usable_state(), AccountState::SignedIn);

    // Expired, and the last refresh failed.
    let failed = StoredCredentials {
        refresh_failed_at: Some(now - 5),
        ..expired.clone()
    };
    store.save(&failed).unwrap();
    assert_eq!(
        usable(now),
        states(AccountState::SignedIn, AccountState::ReauthRequired)
    );
    assert_eq!(account.usable_state(), AccountState::ReauthRequired);
    assert_eq!(account.view().state, AccountState::SignedIn);
    let page = account.usable_view();
    assert_eq!(page.state, AccountState::ReauthRequired);
    assert_eq!(page.region, Some(Region::Global));
    assert!(!format!("{page:?}").contains(USER));

    // A refresh failed while the access token still has time left (after
    // a refused call): calls go on with it until it is due.
    store
        .save(&StoredCredentials {
            expires_at: now + 3600,
            ..failed.clone()
        })
        .unwrap();
    assert_eq!(
        usable(now),
        states(AccountState::SignedIn, AccountState::SignedIn)
    );
    assert_eq!(
        usable(now + 3600 - 30),
        states(AccountState::SignedIn, AccountState::ReauthRequired)
    );

    // No refresh token: usable until the token is due.
    store
        .save(&StoredCredentials {
            refresh_token: None,
            expires_at: now + 600,
            ..expired.clone()
        })
        .unwrap();
    assert_eq!(
        usable(now),
        states(AccountState::SignedIn, AccountState::SignedIn)
    );
    assert_eq!(
        usable(now + 600 - 30),
        states(AccountState::SignedIn, AccountState::ReauthRequired)
    );

    // The marker a refused refresh leaves.
    std::fs::write(
        store.auth_path(),
        serde_json::to_vec(&ReauthMarker {
            reauth_required: true,
            region: Region::Global,
            user_id: Some(USER.to_string()),
            generation: 2,
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        usable(now),
        states(AccountState::ReauthRequired, AccountState::ReauthRequired)
    );

    // An unreadable file is signed out.
    std::fs::write(store.auth_path(), b"{").unwrap();
    assert_eq!(
        usable(now),
        states(AccountState::SignedOut, AccountState::SignedOut)
    );
}

#[tokio::test]
async fn a_link_is_reused_per_region_and_replaced_for_another() {
    let dir = tempfile::tempdir().unwrap();
    let account = account_at(dir.path(), "http://127.0.0.1:9");

    let first = account.start_link(Region::Global).await.unwrap();
    assert_eq!(first.expires_in, 600);
    assert_eq!(first.params.state.len(), 43);
    assert!(account.view().link_pending);

    let again = account.start_link(Region::Global).await.unwrap();
    assert_eq!(again.params, first.params);
    assert!(again.expires_in <= 600 && again.expires_in >= 590);

    // Another region closes the waiting listener.
    let cn = account.start_link(Region::Cn).await.unwrap();
    assert_ne!(cn.params, first.params);
    let started = Instant::now();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    while client.get(&first.params.redirect_uri).send().await.is_ok() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "old listener still open"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(account.view().link_pending);
    assert_eq!(account.view().link_error, None);

    account.cancel_link();
    assert!(!account.view().link_pending);
}

/// Closing the sign-in a call started leaves alone one that has replaced
/// it, and one the call only reused.
#[tokio::test]
async fn closing_a_started_link_leaves_other_calls_links_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let account = account_at(dir.path(), "http://127.0.0.1:9");
    let first = account.start_link(Region::Global).await.unwrap();
    assert!(!first.reused);
    let cn = account.start_link(Region::Cn).await.unwrap();
    account.cancel_started_link(&first);
    assert!(account.link_pending(), "replaced since");

    let again = account.start_link(Region::Cn).await.unwrap();
    assert!(again.reused);
    assert_eq!(again.params, cn.params);
    account.cancel_started_link(&again);
    assert!(account.link_pending(), "reused");

    account.cancel_started_link(&cn);
    assert!(!account.link_pending());
}

#[tokio::test]
async fn a_finished_link_has_written_the_credentials() {
    let (issuer, server) = token_endpoint().await;
    let dir = tempfile::tempdir().unwrap();
    let account = account_at(dir.path(), &issuer);
    // Replaces credentials of another account.
    account
        .token_store()
        .save(&credentials(Region::Global, Some("someone-else")))
        .unwrap();

    let start = account.start_link(Region::Global).await.unwrap();
    assert_eq!(
        callback(&start.params, &[("code", "c"), ("iss", &issuer)]).await,
        200
    );
    let view = wait_for(&account, |view| !view.link_pending).await;
    assert_eq!(view.state, AccountState::SignedIn);
    assert_eq!(view.link_error, None);
    let creds = account.token_store().load_credentials().unwrap().unwrap();
    assert_eq!(creds.generation, 2);
    assert_eq!(creds.user_id.as_deref(), Some(USER));
    server.abort();
}

#[tokio::test]
async fn a_declined_link_is_remembered_until_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let issuer = "http://127.0.0.1:9";
    let account = account_at(dir.path(), issuer);

    let start = account.start_link(Region::Global).await.unwrap();
    // Not this sign-in's state: refused, still waiting.
    let mut wrong = start.params.clone();
    wrong.state = "x".repeat(43);
    assert_eq!(callback(&wrong, &[("error", "access_denied")]).await, 400);
    assert!(account.view().link_pending);

    assert_eq!(
        callback(
            &start.params,
            &[("error", "access_denied"), ("iss", issuer)]
        )
        .await,
        200
    );
    let view = wait_for(&account, |view| !view.link_pending).await;
    assert_eq!(view.link_error, Some("access_denied"));
    assert_eq!(view.state, AccountState::SignedOut);
    assert_eq!(
        serde_json::to_value(&view).unwrap()["link_error"],
        "access_denied"
    );

    // A new sign-in clears it.
    account.start_link(Region::Global).await.unwrap();
    assert_eq!(account.view().link_error, None);
    assert!(account.view().link_pending);
    account.cancel_link();
}

#[tokio::test]
async fn the_authorize_url_is_the_regions_website_without_discovery() {
    let dir = tempfile::tempdir().unwrap();
    let account = GatewayAccount::new(AccountConfig {
        token_store_dir: Some(dir.path().to_path_buf()),
        ..AccountConfig::default()
    });
    let start = account.start_link(Region::Cn).await.unwrap();
    let url = account.authorize_url(Region::Cn, &start.params).unwrap();
    let parsed = url::Url::parse(&url).unwrap();
    assert_eq!(
        format!(
            "{}://{}{}",
            parsed.scheme(),
            parsed.host_str().unwrap(),
            parsed.path()
        ),
        "https://meshy.cn/oauth/authorize"
    );
    let query: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    assert_eq!(query["client_id"], "meshy-dcc");
    assert_eq!(query["resource"], "https://mcp.meshy.cn/mcp");
    assert_eq!(query["state"], start.params.state);
    assert_eq!(query["code_challenge_method"], "S256");
    account.cancel_link();
}

#[tokio::test]
async fn a_waiting_link_counts_as_activity() {
    let dir = tempfile::tempdir().unwrap();
    let account = account_at(dir.path(), "http://127.0.0.1:9");
    let probe = account.activity_probe();
    assert!(!probe());
    account.start_link(Region::Global).await.unwrap();
    assert!(probe());
    account.cancel_link();
    assert!(!probe());
}
