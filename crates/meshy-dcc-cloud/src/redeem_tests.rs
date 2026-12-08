//! Redeem against a local mock of Meshy's OAuth and ticket endpoints.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::*;
use crate::OAUTH_CLIENT_ID;
use crate::import_params::is_import_ticket;
use crate::profile::Region;
use crate::token_store::{ReauthMarker, StoredCredentials, now_unix_secs};

const TICKET: &str = "mdt_BwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSY";
const CDN_URL: &str = "https://assets.meshy.ai/x/model.glb?Signature=s3cr3t";

#[derive(Clone)]
struct Answer {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

fn json_answer(status: u16, body: Value) -> Answer {
    Answer {
        status,
        headers: vec![("content-type", "application/json".to_string())],
        body: body.to_string(),
    }
}

fn text_answer(status: u16, body: &str) -> Answer {
    Answer {
        status,
        headers: vec![("content-type", "text/html".to_string())],
        body: body.to_string(),
    }
}

fn with_header(mut answer: Answer, name: &'static str, value: &str) -> Answer {
    answer.headers.push((name, value.to_string()));
    answer
}

fn redeemed() -> Answer {
    json_answer(
        200,
        json!({
            "url": CDN_URL,
            "format": "glb",
            "file_name": "model.glb",
            "url_expires_at": "2026-12-08T12:00:00Z"
        }),
    )
}

fn renewed(access_token: &str) -> Answer {
    json_answer(
        200,
        json!({
            "access_token": access_token,
            "refresh_token": "refresh-2",
            "token_type": "Bearer",
            "expires_in": 3600,
            "user_id": "user-1"
        }),
    )
}

fn invalid_token() -> Answer {
    with_header(
        json_answer(401, json!({"code": "unauthorized"})),
        "www-authenticate",
        "Bearer error=\"invalid_token\"",
    )
}

#[derive(Clone)]
struct RedeemCall {
    authorization: Option<String>,
    accept: Option<String>,
    body: Value,
}

#[derive(Clone, Default)]
struct Script {
    redeem: Arc<Mutex<VecDeque<Answer>>>,
    token: Arc<Mutex<VecDeque<Answer>>>,
    redeem_calls: Arc<Mutex<Vec<RedeemCall>>>,
    token_calls: Arc<AtomicUsize>,
}

fn respond(answer: Option<Answer>) -> Response {
    let answer = answer.unwrap_or_else(|| text_answer(500, "script exhausted"));
    let mut response = (
        StatusCode::from_u16(answer.status).unwrap(),
        answer.body.clone(),
    )
        .into_response();
    for (name, value) in answer.headers {
        response.headers_mut().insert(
            HeaderName::from_static(name),
            HeaderValue::from_str(&value).unwrap(),
        );
    }
    response
}

async fn redeem_route(State(script): State<Script>, headers: HeaderMap, body: Bytes) -> Response {
    let header = |name: http::header::HeaderName| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    script.redeem_calls.lock().push(RedeemCall {
        authorization: header(http::header::AUTHORIZATION),
        accept: header(http::header::ACCEPT),
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    });
    let answer = script.redeem.lock().pop_front();
    respond(answer)
}

async fn token_route(State(script): State<Script>) -> Response {
    script.token_calls.fetch_add(1, Ordering::SeqCst);
    let answer = script.token.lock().pop_front();
    respond(answer)
}

struct MockMeshy {
    base: String,
    script: Script,
    _dir: tempfile::TempDir,
    store: TokenStore,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for MockMeshy {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl MockMeshy {
    async fn start() -> Self {
        let script = Script::default();
        let app = Router::new()
            .route(REDEEM_PATH, post(redeem_route))
            .route("/openapi/oauth/token", post(token_route))
            .with_state(script.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        Self {
            base,
            script,
            _dir: dir,
            store,
            server,
        }
    }

    fn redeem_answers(&self, answers: impl IntoIterator<Item = Answer>) {
        self.script.redeem.lock().extend(answers);
    }

    fn token_answers(&self, answers: impl IntoIterator<Item = Answer>) {
        self.script.token.lock().extend(answers);
    }

    fn redeem_calls(&self) -> Vec<RedeemCall> {
        self.script.redeem_calls.lock().clone()
    }

    fn token_calls(&self) -> usize {
        self.script.token_calls.load(Ordering::SeqCst)
    }

    /// Signed in at this mock, the access token valid for `expires_in`.
    fn sign_in(&self, expires_in: u64) {
        self.sign_in_at(&self.base.clone(), expires_in, Some("refresh-1"));
    }

    fn sign_in_at(&self, issuer: &str, expires_in: u64, refresh_token: Option<&str>) {
        let now = now_unix_secs();
        self.store
            .save(&StoredCredentials {
                region: Region::Global,
                issuer: issuer.to_string(),
                mcp_resource: format!("{issuer}/mcp"),
                client_id: OAUTH_CLIENT_ID.to_string(),
                access_token: "access-1".to_string(),
                refresh_token: refresh_token.map(str::to_string),
                token_type: "Bearer".to_string(),
                scope: None,
                expires_at: now + expires_in,
                generation: 1,
                updated_at: now,
                user_id: Some("user-1".to_string()),
                token_endpoint: None,
            })
            .unwrap();
    }

    async fn redeem(&self) -> Result<RedeemedAsset, RedeemFailure> {
        MeshyTicketRedeemer::new(self.store.clone())
            .redeem(TICKET)
            .await
    }
}

#[test]
fn ticket_format_is_mdt_and_43_base64url_characters() {
    assert!(is_import_ticket(TICKET));
    assert!(is_import_ticket(&format!(
        "mdt_{}",
        "-_aZ09".repeat(7) + "x"
    )));
    for bad in [
        "",
        "mdt_",
        &TICKET[..46],
        &format!("{TICKET}A"),
        &TICKET.replacen("mdt_", "mdx_", 1),
        &TICKET.replacen("mdt_", "MDT_", 1),
        &TICKET.replacen('B', "+", 1),
        &TICKET.replacen('B', "/", 1),
        &TICKET.replacen('B', "=", 1),
        &TICKET.replacen('B', "é", 1)[..47],
        &format!(" {}", &TICKET[..46]),
    ] {
        assert!(!is_import_ticket(bad), "{bad:?}");
    }
}

#[tokio::test]
async fn a_ticket_redeems_with_the_stored_meshy_dcc_token() {
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([redeemed()]);

    let asset = meshy.redeem().await.unwrap();
    assert_eq!(asset.url, CDN_URL);
    assert_eq!(asset.format, "glb");
    assert_eq!(asset.file_name, "model.glb");
    assert!(!format!("{asset:?}").contains("s3cr3t"));

    let calls = meshy.redeem_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].authorization.as_deref(), Some("Bearer access-1"));
    assert_eq!(calls[0].accept.as_deref(), Some("application/json"));
    assert_eq!(calls[0].body, json!({ "ticket": TICKET }));
    assert_eq!(meshy.token_calls(), 0);
}

/// Every row of the redeem error map: the job code, whether the website may
/// retry, and that nothing of the answer reaches the message.
#[tokio::test]
async fn every_redeem_answer_maps_to_its_job_code() {
    use RedeemFailure::*;
    let cases: Vec<(&str, Answer, RedeemFailure)> = vec![
        (
            "400 invalid_ticket",
            json_answer(400, json!({"code": "invalid_ticket", "message": "LEAK"})),
            Internal,
        ),
        (
            "403 client_not_allowed",
            json_answer(
                403,
                json!({"code": "client_not_allowed", "message": "LEAK"}),
            ),
            Internal,
        ),
        (
            "403 ticket_account_mismatch",
            json_answer(
                403,
                json!({"code": "ticket_account_mismatch", "message": "LEAK"}),
            ),
            AccountMismatch,
        ),
        (
            "404 ticket_not_found",
            json_answer(404, json!({"code": "ticket_not_found", "message": "LEAK"})),
            TicketExpired,
        ),
        (
            "429 without Retry-After",
            text_answer(429, "<html>LEAK</html>"),
            Unavailable,
        ),
        (
            "429 Retry-After 0",
            with_header(text_answer(429, "LEAK"), "retry-after", "0"),
            Unavailable,
        ),
        (
            "429 Retry-After 11",
            with_header(text_answer(429, "LEAK"), "retry-after", "11"),
            Unavailable,
        ),
        (
            "429 Retry-After 1.5",
            with_header(text_answer(429, "LEAK"), "retry-after", "1.5"),
            Unavailable,
        ),
        (
            "429 Retry-After as a date",
            with_header(
                text_answer(429, "LEAK"),
                "retry-after",
                "Wed, 21 Oct 2026 07:28:00 GMT",
            ),
            Unavailable,
        ),
        ("500", text_answer(500, "LEAK"), Unavailable),
        (
            "502 html",
            text_answer(502, "<html>LEAK</html>"),
            Unavailable,
        ),
        (
            "503 with a known code",
            json_answer(503, json!({"code": "ticket_not_found"})),
            Unavailable,
        ),
        (
            "302",
            with_header(text_answer(302, "LEAK"), "location", CDN_URL),
            Unavailable,
        ),
        (
            "200 that is not the agreed JSON",
            json_answer(200, json!({"message": "LEAK"})),
            Unavailable,
        ),
        (
            "200 html",
            text_answer(200, "<html>LEAK</html>"),
            Unavailable,
        ),
        (
            "400 with another code",
            json_answer(400, json!({"code": "bad_request"})),
            Internal,
        ),
        (
            "403 with another code",
            json_answer(403, json!({"code": "ticket_not_found"})),
            Internal,
        ),
        (
            "404 that is not the agreed JSON",
            text_answer(404, "404 page not found"),
            Internal,
        ),
        (
            "404 with the code under error",
            json_answer(404, json!({"error": "ticket_not_found"})),
            Internal,
        ),
        ("418", text_answer(418, "LEAK"), Internal),
    ];
    for (name, answer, expected) in cases {
        let meshy = MockMeshy::start().await;
        meshy.sign_in(3600);
        meshy.redeem_answers([answer]);
        let failure = meshy.redeem().await.unwrap_err();
        assert_eq!(failure, expected, "{name}");
        assert_eq!(meshy.redeem_calls().len(), 1, "{name}: one request only");
        assert_eq!(meshy.token_calls(), 0, "{name}");
        assert!(!failure.message().contains("LEAK"), "{name}");
    }

    assert_eq!(
        [
            Internal,
            ReauthRequired,
            AccountMismatch,
            TicketExpired,
            Unavailable
        ]
        .map(|f| (f.code(), f.retryable())),
        [
            ("internal_error", false),
            ("account_reauth_required", false),
            ("account_mismatch", false),
            ("ticket_expired", true),
            ("download_failed", true),
        ]
    );
}

#[tokio::test]
async fn a_short_retry_after_waits_once() {
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([
        with_header(text_answer(429, "slow down"), "retry-after", "1"),
        redeemed(),
    ]);
    let started = Instant::now();
    assert_eq!(meshy.redeem().await.unwrap().url, CDN_URL);
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(meshy.redeem_calls().len(), 2);

    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([
        with_header(text_answer(429, "slow down"), "retry-after", "1"),
        with_header(text_answer(429, "slow down"), "retry-after", "1"),
        redeemed(),
    ]);
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::Unavailable));
    assert_eq!(meshy.redeem_calls().len(), 2, "waits only once");
}

#[tokio::test]
async fn a_401_refreshes_once_then_redeems_with_the_new_token() {
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([invalid_token(), redeemed()]);
    meshy.token_answers([renewed("access-2")]);

    assert_eq!(meshy.redeem().await.unwrap().url, CDN_URL);
    let calls = meshy.redeem_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].authorization.as_deref(), Some("Bearer access-2"));
    assert_eq!(meshy.token_calls(), 1);
    let stored = meshy.store.load_credentials().unwrap().unwrap();
    assert_eq!(stored.access_token, "access-2");
    assert_eq!(stored.generation, 2);
}

/// A 401 whose refresh finds a newer sign-in (another account or region)
/// redeems at that sign-in's issuer, with its token.
#[tokio::test]
async fn a_401_after_a_new_sign_in_redeems_at_its_issuer() {
    let first = MockMeshy::start().await;
    let second = MockMeshy::start().await;
    first.sign_in(3600);
    first.redeem_answers([invalid_token()]);
    second.redeem_answers([redeemed()]);

    // The refresh waits while the new sign-in is stored.
    let lock = first.store.acquire_refresh_lock().await.unwrap();
    let redeemer = MeshyTicketRedeemer::new(first.store.clone());
    let redeem = tokio::spawn(async move { redeemer.redeem(TICKET).await });
    while first.redeem_calls().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut signed_in_again = first.store.load_credentials().unwrap().unwrap();
    signed_in_again.issuer = second.base.clone();
    signed_in_again.mcp_resource = format!("{}/mcp", second.base);
    signed_in_again.access_token = "access-other".to_string();
    signed_in_again.generation = 2;
    first.store.save(&signed_in_again).unwrap();
    drop(lock);

    assert_eq!(redeem.await.unwrap().unwrap().url, CDN_URL);
    assert_eq!(first.redeem_calls().len(), 1);
    let calls = second.redeem_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].authorization.as_deref(),
        Some("Bearer access-other")
    );
    assert_eq!(first.token_calls() + second.token_calls(), 0);
}

#[tokio::test]
async fn still_401_after_the_refresh_needs_a_new_sign_in() {
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([invalid_token(), invalid_token(), redeemed()]);
    meshy.token_answers([renewed("access-2")]);

    assert_eq!(meshy.redeem().await, Err(RedeemFailure::ReauthRequired));
    assert_eq!(meshy.redeem_calls().len(), 2, "one retry only");
    assert_eq!(meshy.token_calls(), 1);
}

#[tokio::test]
async fn a_refused_refresh_token_leaves_the_reauth_marker() {
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([invalid_token()]);
    meshy.token_answers([json_answer(400, json!({"error": "invalid_grant"}))]);

    assert_eq!(meshy.redeem().await, Err(RedeemFailure::ReauthRequired));
    match meshy.store.load().unwrap() {
        Some(StoredAuth::ReauthRequired(marker)) => assert_eq!(
            marker,
            ReauthMarker {
                reauth_required: true,
                region: Region::Global,
                user_id: Some("user-1".to_string()),
                generation: 2,
            }
        ),
        other => panic!("expected the reauth marker, got {other:?}"),
    }
    let raw = std::fs::read_to_string(meshy.store.auth_path()).unwrap();
    assert!(
        !raw.contains("access-1") && !raw.contains("refresh-1"),
        "{raw}"
    );
}

/// Every row of the "refresh result" map, for a refresh before the redeem
/// (the stored access token is about to expire). The ticket is never sent.
#[tokio::test]
async fn every_refresh_outcome_maps_to_its_job_code() {
    use RedeemFailure::*;
    let cases: Vec<(&str, Answer, RedeemFailure, bool)> = vec![
        (
            "429 temporarily_unavailable",
            json_answer(429, json!({"error": "temporarily_unavailable"})),
            Unavailable,
            true,
        ),
        (
            "400 temporarily_unavailable",
            json_answer(400, json!({"error": "temporarily_unavailable"})),
            Unavailable,
            true,
        ),
        (
            "429 html",
            text_answer(429, "<html>busy</html>"),
            Unavailable,
            true,
        ),
        ("503", text_answer(503, "down"), Unavailable, true),
        (
            "307",
            with_header(text_answer(307, ""), "location", "https://example.com/"),
            Unavailable,
            true,
        ),
        (
            "200 not a token",
            text_answer(200, "<html>"),
            Unavailable,
            true,
        ),
        (
            "invalid_client",
            json_answer(401, json!({"error": "invalid_client"})),
            Internal,
            true,
        ),
        (
            "invalid_target",
            json_answer(400, json!({"error": "invalid_target"})),
            Internal,
            true,
        ),
        (
            "invalid_grant",
            json_answer(400, json!({"error": "invalid_grant"})),
            ReauthRequired,
            false,
        ),
    ];
    for (name, answer, expected, keeps_credentials) in cases {
        let meshy = MockMeshy::start().await;
        meshy.sign_in(10);
        meshy.token_answers([answer]);
        assert_eq!(meshy.redeem().await, Err(expected), "{name}");
        assert_eq!(meshy.token_calls(), 1, "{name}");
        assert!(meshy.redeem_calls().is_empty(), "{name}: ticket sent");
        assert_eq!(
            meshy.store.load_credentials().unwrap().is_some(),
            keeps_credentials,
            "{name}"
        );
    }
}

#[tokio::test]
async fn an_unreachable_service_is_temporary() {
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    // The redeem itself.
    let meshy = MockMeshy::start().await;
    meshy.sign_in_at(&closed, 3600, Some("refresh-1"));
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::Unavailable));
    // The refresh before it.
    let meshy = MockMeshy::start().await;
    meshy.sign_in_at(&closed, 10, Some("refresh-1"));
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::Unavailable));
    assert!(meshy.store.load_credentials().unwrap().is_some());
}

/// A ticket alone redeems nothing: without a usable `meshy-dcc` sign-in it
/// never leaves the machine.
#[tokio::test]
async fn no_usable_sign_in_never_sends_the_ticket() {
    // Signed out.
    let meshy = MockMeshy::start().await;
    meshy.redeem_answers([redeemed()]);
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::ReauthRequired));
    assert!(meshy.redeem_calls().is_empty());

    // The reauth marker.
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    let lock = meshy.store.acquire_refresh_lock().await.unwrap();
    meshy
        .store
        .save_marker_locked(
            &ReauthMarker {
                reauth_required: true,
                region: Region::Global,
                user_id: None,
                generation: 2,
            },
            &lock,
        )
        .unwrap();
    drop(lock);
    meshy.redeem_answers([redeemed()]);
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::ReauthRequired));
    assert!(meshy.redeem_calls().is_empty());

    // An expiring token without a refresh token.
    let meshy = MockMeshy::start().await;
    meshy.sign_in_at(&meshy.base.clone(), 10, None);
    meshy.redeem_answers([redeemed()]);
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::ReauthRequired));
    assert!(meshy.redeem_calls().is_empty());
    assert_eq!(meshy.token_calls(), 0);

    // An unreadable credential file.
    let meshy = MockMeshy::start().await;
    std::fs::write(meshy.store.auth_path(), b"{not json").unwrap();
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::Internal));
}

/// The redeem goes only to an HTTPS issuer (plain HTTP on loopback for
/// tests), taken from the stored credentials.
#[tokio::test]
async fn the_issuer_must_be_https() {
    let meshy = MockMeshy::start().await;
    meshy.sign_in_at("http://example.com", 3600, Some("refresh-1"));
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::Internal));
    // Nor may it carry a query or fragment.
    for suffix in ["?x=1", "#x"] {
        let meshy = MockMeshy::start().await;
        meshy.sign_in_at(&format!("{}{suffix}", meshy.base), 3600, Some("refresh-1"));
        meshy.redeem_answers([redeemed()]);
        assert_eq!(
            meshy.redeem().await,
            Err(RedeemFailure::Internal),
            "{suffix}"
        );
        assert!(meshy.redeem_calls().is_empty(), "{suffix}");
    }
}

/// An answer larger than any agreed one is not read: a success is a service
/// in the way, and a refusal's code is not taken from it.
#[tokio::test]
async fn an_oversized_answer_is_not_read() {
    let padding = "x".repeat(70 * 1024);
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([
        json_answer(
            200,
            json!({
                "url": CDN_URL,
                "format": "glb",
                "file_name": "model.glb",
                "url_expires_at": "2026-12-08T12:00:00Z",
                "padding": padding,
            }),
        ),
        json_answer(
            403,
            json!({"code": "ticket_account_mismatch", "padding": padding}),
        ),
    ]);
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::Unavailable));
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::Internal));
}

#[tokio::test]
async fn the_local_account_comes_from_the_credential_file() {
    let meshy = MockMeshy::start().await;
    let redeemer = MeshyTicketRedeemer::new(meshy.store.clone());
    assert_eq!(redeemer.local_account(), LocalAccount::SignedOut);
    meshy.sign_in(3600);
    assert_eq!(
        redeemer.local_account(),
        LocalAccount::SignedIn {
            region: Region::Global,
            user_id: Some("user-1".to_string()),
        }
    );
}
