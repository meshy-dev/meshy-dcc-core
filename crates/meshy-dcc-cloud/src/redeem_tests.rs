//! Redeem against a local mock of Meshy's OAuth and ticket endpoints.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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

/// The target connector's formats, in its order of preference.
fn formats() -> Vec<String> {
    ["fbx", "obj", "glb"].map(str::to_string).to_vec()
}

#[derive(Clone)]
struct Answer {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
    /// How long the endpoint takes to answer.
    delay: Duration,
}

fn json_answer(status: u16, body: Value) -> Answer {
    Answer {
        status,
        headers: vec![("content-type", "application/json".to_string())],
        body: body.to_string(),
        delay: Duration::ZERO,
    }
}

fn text_answer(status: u16, body: &str) -> Answer {
    Answer {
        status,
        headers: vec![("content-type", "text/html".to_string())],
        body: body.to_string(),
        delay: Duration::ZERO,
    }
}

fn with_header(mut answer: Answer, name: &'static str, value: &str) -> Answer {
    answer.headers.push((name, value.to_string()));
    answer
}

fn after(delay: Duration, mut answer: Answer) -> Answer {
    answer.delay = delay;
    answer
}

fn redeemed() -> Answer {
    json_answer(200, ready("glb", false))
}

fn ready(format: &str, animation: bool) -> Value {
    json!({
        "status": "ready",
        "url": CDN_URL,
        "format": format,
        "animation": animation,
        "file_name": format!("model.{format}"),
        "url_expires_at": "2026-12-08T12:00:00Z"
    })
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
    if let Some(delay) = answer.as_ref().map(|answer| answer.delay) {
        tokio::time::sleep(delay).await;
    }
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
                sign_in_id: None,
                refresh_failed_at: None,
            })
            .unwrap();
    }

    async fn redeem(&self) -> Result<RedeemAnswer, RedeemFailure> {
        self.redeem_with(&formats()).await
    }

    async fn redeem_with(&self, formats: &[String]) -> Result<RedeemAnswer, RedeemFailure> {
        MeshyTicketRedeemer::new(self.store.clone())
            .redeem(TICKET, formats)
            .await
    }
}

/// The file of a `ready` answer.
fn ready_asset(outcome: Result<RedeemAnswer, RedeemFailure>) -> RedeemedAsset {
    match outcome {
        Ok(RedeemAnswer::Ready(asset)) => asset,
        other => panic!("expected a ready answer, got {other:?}"),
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

    let asset = ready_asset(meshy.redeem().await);
    assert_eq!(asset.url, CDN_URL);
    assert_eq!(asset.format, "glb");
    assert!(!asset.animation);
    assert_eq!(asset.file_name, "model.glb");
    assert!(!format!("{asset:?}").contains("s3cr3t"));

    let calls = meshy.redeem_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].authorization.as_deref(), Some("Bearer access-1"));
    assert_eq!(calls[0].accept.as_deref(), Some("application/json"));
    assert_eq!(
        calls[0].body,
        json!({ "ticket": TICKET, "formats": ["fbx", "obj", "glb"] })
    );
    assert_eq!(meshy.token_calls(), 0);
}

/// Meshy answers with the format it chose of those sent, and whether the
/// file carries animation.
#[tokio::test]
async fn the_answer_names_the_chosen_format_and_animation() {
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([json_answer(200, ready("fbx", true))]);
    let asset = ready_asset(meshy.redeem().await);
    assert_eq!(asset.format, "fbx");
    assert!(asset.animation);
    assert_eq!(asset.file_name, "model.fbx");
}

/// Meshy may say whether the file holds a skeleton and name its animations.
/// Not saying differs from naming none, and neither fails the redeem.
#[tokio::test]
async fn the_answer_may_name_the_skeleton_and_the_animations() {
    let names = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
    for (skeletal, animation_names, expected) in [
        (None, None, (None, None)),
        (Some(json!(true)), Some(json!([])), (Some(true), names(&[]))),
        (
            Some(json!(true)),
            Some(json!(["Walking", "我的 dance"])),
            (Some(true), names(&["Walking", "我的 dance"])),
        ),
        (Some(json!(false)), None, (Some(false), None)),
        (Some(json!(null)), Some(json!(null)), (None, None)),
        (Some(json!("yes")), Some(json!(["a", 1])), (None, None)),
        (Some(json!(1)), Some(json!("Walking")), (None, None)),
    ] {
        let mut answer = ready("glb", true);
        for (key, value) in [("skeletal", skeletal), ("animation_names", animation_names)] {
            if let Some(value) = value {
                answer[key] = value;
            }
        }
        let meshy = MockMeshy::start().await;
        meshy.sign_in(3600);
        meshy.redeem_answers([json_answer(200, answer.clone())]);
        let asset = ready_asset(meshy.redeem().await);
        let names = asset.animation_names.map(|names| names.0);
        assert_eq!((asset.skeletal, names), expected, "{answer}");
    }
}

/// A format that was not asked for is not the agreed answer, and an answer
/// whose `status` is not `ready`, or without `animation`, is not a ready one.
#[tokio::test]
async fn a_ready_answer_must_name_an_asked_format_and_animation() {
    use RedeemFailure::*;
    let mut no_animation = ready("glb", false);
    no_animation.as_object_mut().unwrap().remove("animation");
    let with_status = |status: Value| {
        let mut answer = ready("glb", false);
        answer["status"] = status;
        answer
    };
    let mut no_status = ready("glb", false);
    no_status.as_object_mut().unwrap().remove("status");
    for (name, body, expected) in [
        ("usdz was not asked for", ready("usdz", false), Internal),
        ("FBX is not fbx", ready("FBX", false), Internal),
        ("zip", ready("zip", false), Internal),
        ("no animation", no_animation, Unavailable),
        (
            "animation is not a boolean",
            json!({"status": "ready", "url": CDN_URL, "format": "glb", "animation": "yes",
                   "file_name": "model.glb", "url_expires_at": "2026-12-08T12:00:00Z"}),
            Unavailable,
        ),
        ("another status", with_status(json!("done")), Unavailable),
        ("status is not a string", with_status(json!(1)), Unavailable),
        ("no status", no_status, Unavailable),
    ] {
        let meshy = MockMeshy::start().await;
        meshy.sign_in(3600);
        meshy.redeem_answers([json_answer(200, body)]);
        assert_eq!(meshy.redeem().await, Err(expected), "{name}");
        assert_eq!(meshy.redeem_calls().len(), 1, "{name}");
    }
}

/// `preparing` asks the job to ask again: core reads only `status` and
/// `retry_after_ms`, which it takes from 1000 to 10000 and otherwise reads
/// as 2000.
#[tokio::test]
async fn a_preparing_answer_says_when_to_ask_again() {
    let preparing = |retry_after_ms: Option<Value>| {
        let mut answer = json!({"status": "preparing"});
        if let Some(ms) = retry_after_ms {
            answer["retry_after_ms"] = ms;
        }
        answer
    };
    let mut with_the_file = ready("glb", false);
    with_the_file["status"] = json!("preparing");
    with_the_file["retry_after_ms"] = json!(1500);
    for (name, body, wait_ms) in [
        ("1500", preparing(Some(json!(1500))), 1500),
        ("the shortest", preparing(Some(json!(1000))), 1000),
        ("the longest", preparing(Some(json!(10_000))), 10_000),
        ("missing", preparing(None), 2000),
        ("0", preparing(Some(json!(0))), 2000),
        ("999", preparing(Some(json!(999))), 2000),
        ("10001", preparing(Some(json!(10_001))), 2000),
        ("50000", preparing(Some(json!(50_000))), 2000),
        ("negative", preparing(Some(json!(-1500))), 2000),
        ("a fraction", preparing(Some(json!(1500.5))), 2000),
        ("a string", preparing(Some(json!("1500"))), 2000),
        ("null", preparing(Some(Value::Null)), 2000),
        ("with the file's fields", with_the_file.clone(), 1500),
    ] {
        let meshy = MockMeshy::start().await;
        meshy.sign_in(3600);
        meshy.redeem_answers([json_answer(200, body)]);
        assert_eq!(
            meshy.redeem().await,
            Ok(RedeemAnswer::Preparing {
                retry_after: Duration::from_millis(wait_ms)
            }),
            "{name}"
        );
        assert_eq!(meshy.redeem_calls().len(), 1, "{name}: asked once");
    }
}

/// Moves the paused test clock on in 1 ms steps. An answer written to a
/// loopback socket reaches its reader a moment later; without the steps the
/// clock could jump to the next deadline (a request timeout) first.
struct ClockTicker(tokio::task::JoinHandle<()>);

impl ClockTicker {
    fn start() -> Self {
        Self(tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }))
    }
}

impl Drop for ClockTicker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One redeem request may take a minute: Meshy holds a request up to about
/// 20 seconds while it prepares the file.
#[tokio::test(start_paused = true)]
async fn a_redeem_request_waits_a_minute_for_its_answer() {
    let _ticker = ClockTicker::start();
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([after(Duration::from_secs(45), redeemed())]);
    let started = tokio::time::Instant::now();
    assert_eq!(ready_asset(meshy.redeem().await).url, CDN_URL);
    assert!(started.elapsed() >= Duration::from_secs(45));

    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([after(Duration::from_secs(61), redeemed())]);
    let started = tokio::time::Instant::now();
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::Unavailable));
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(60) && waited < Duration::from_secs(61),
        "{waited:?}"
    );
    assert_eq!(meshy.redeem_calls().len(), 1);
}

/// Only a 200 hands over the file. Any other success status is an
/// unexpected answer, even with a ready body, and is not sent again.
#[tokio::test]
async fn a_success_status_other_than_200_is_unexpected() {
    for status in [201, 202, 203, 206] {
        let meshy = MockMeshy::start().await;
        meshy.sign_in(3600);
        meshy.redeem_answers([json_answer(status, ready("glb", false))]);
        assert_eq!(
            meshy.redeem().await,
            Err(RedeemFailure::Internal),
            "{status}"
        );
        assert_eq!(meshy.redeem_calls().len(), 1, "{status}");
    }
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([text_answer(204, "")]);
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::Internal));
    assert_eq!(meshy.redeem_calls().len(), 1);
}

/// The formats sent are checked first: a list Meshy would refuse as
/// `invalid_formats` never leaves the machine.
#[tokio::test]
async fn invalid_formats_are_never_sent() {
    let many: Vec<String> = (0..17).map(|n| format!("f{n}")).collect();
    let sixteen: Vec<String> = (0..16).map(|n| format!("f{n}")).collect();
    assert!(are_redeem_formats(&sixteen));
    for (name, formats) in [
        ("none", Vec::new()),
        ("seventeen", many),
        ("zip", vec!["glb".to_string(), "zip".to_string()]),
        ("uppercase", vec!["FBX".to_string()]),
        ("repeated", vec!["glb".to_string(), "glb".to_string()]),
        ("space", vec!["gl b".to_string()]),
        ("empty", vec![String::new()]),
        ("too long", vec!["abcdefghijklmnopq".to_string()]),
    ] {
        assert!(!are_redeem_formats(&formats), "{name}");
        let meshy = MockMeshy::start().await;
        meshy.sign_in(3600);
        meshy.redeem_answers([redeemed()]);
        assert_eq!(
            meshy.redeem_with(&formats).await,
            Err(RedeemFailure::Internal),
            "{name}"
        );
        assert!(meshy.redeem_calls().is_empty(), "{name}: sent");
    }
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
            NotLinked,
            ReauthRequired,
            AccountMismatch,
            TicketExpired,
            Unavailable,
            NoCommonFormat {
                available_formats: None
            },
            DownloadNotAllowed {
                reason: DownloadRefusal::Paywall,
                retry_after_ms: None
            },
        ]
        .map(|f| (f.code(), f.retryable())),
        [
            ("internal_error", false),
            ("account_not_linked", false),
            ("account_reauth_required", false),
            ("account_mismatch", false),
            ("ticket_expired", true),
            ("download_failed", true),
            ("no_common_format", false),
            ("download_not_allowed", false),
        ]
    );
}

fn not_allowed(status: u16, body: Value) -> Answer {
    let mut body = body;
    body["code"] = json!("download_not_allowed");
    body["message"] = json!("LEAK");
    json_answer(status, body)
}

/// `no_common_format` brings the formats the model has, checked; the other
/// 400 and 422 answers are unexpected.
#[tokio::test]
async fn no_common_format_and_invalid_formats_map_to_their_codes() {
    use RedeemFailure::*;
    let available = |formats: &[&str]| NoCommonFormat {
        available_formats: Some(formats.iter().map(|f| f.to_string()).collect()),
    };
    let many: Vec<String> = (0..20).map(|n| format!("f{n}")).collect();
    let cases: Vec<(&str, Answer, RedeemFailure)> = vec![
        (
            "422 no_common_format with available_formats",
            json_answer(
                422,
                json!({"code": "no_common_format", "message": "LEAK", "available_formats": ["glb", "usdz"]}),
            ),
            available(&["glb", "usdz"]),
        ),
        (
            "422 no_common_format without available_formats",
            json_answer(422, json!({"code": "no_common_format"})),
            NoCommonFormat {
                available_formats: None,
            },
        ),
        (
            "422 no_common_format with an empty list",
            json_answer(
                422,
                json!({"code": "no_common_format", "available_formats": []}),
            ),
            NoCommonFormat {
                available_formats: None,
            },
        ),
        (
            "422 no_common_format with malformed entries",
            json_answer(
                422,
                json!({"code": "no_common_format",
                       "available_formats": [" GLB ", "glb", "zip", "a/b", 3, null, "abcdefghijklmnopq", "fbx"]}),
            ),
            available(&["glb", "fbx"]),
        ),
        (
            "422 no_common_format with a list that is not one",
            json_answer(
                422,
                json!({"code": "no_common_format", "available_formats": "glb,fbx"}),
            ),
            NoCommonFormat {
                available_formats: None,
            },
        ),
        (
            "422 no_common_format with too many formats",
            json_answer(
                422,
                json!({"code": "no_common_format", "available_formats": many}),
            ),
            NoCommonFormat {
                available_formats: Some(many[..16].to_vec()),
            },
        ),
        (
            "422 no_common_format nested under details",
            json_answer(
                422,
                json!({"code": "no_common_format", "details": {"available_formats": ["glb"]}}),
            ),
            NoCommonFormat {
                available_formats: None,
            },
        ),
        (
            "400 invalid_formats",
            json_answer(400, json!({"code": "invalid_formats", "message": "LEAK"})),
            Internal,
        ),
        (
            "422 with another code",
            json_answer(422, json!({"code": "animation_not_supported"})),
            Internal,
        ),
        ("422 html", text_answer(422, "<html>LEAK</html>"), Internal),
        (
            "400 no_common_format",
            json_answer(400, json!({"code": "no_common_format"})),
            Internal,
        ),
        (
            "402",
            json_answer(402, json!({"code": "no_common_format"})),
            Internal,
        ),
    ];
    for (name, answer, expected) in cases {
        let meshy = MockMeshy::start().await;
        meshy.sign_in(3600);
        meshy.redeem_answers([answer]);
        let failure = meshy.redeem().await.unwrap_err();
        assert_eq!(failure, expected, "{name}");
        assert_eq!(meshy.redeem_calls().len(), 1, "{name}: one request only");
        assert!(!failure.message().contains("LEAK"), "{name}");
    }
}

/// `download_not_allowed` is final whatever the status: only the five
/// reasons are kept, and `retry_after_ms` only as a positive integer.
#[tokio::test]
async fn download_not_allowed_is_read_from_the_code_on_any_status() {
    use DownloadRefusal::*;
    let refused = |reason, retry_after_ms| RedeemFailure::DownloadNotAllowed {
        reason,
        retry_after_ms,
    };
    let mut cases: Vec<(String, Answer, RedeemFailure)> = Vec::new();
    for (reason, expected) in [
        ("quota_exhausted", QuotaExhausted),
        ("paywall", Paywall),
        ("moderation", Moderation),
        ("not_found", NotFound),
        ("rate_limited", RateLimited),
        ("teapot", Other),
        ("RATE_LIMITED", Other),
    ] {
        cases.push((
            format!("403 {reason}"),
            not_allowed(403, json!({"reason": reason})),
            refused(expected, None),
        ));
    }
    cases.push((
        "403 without a reason".into(),
        not_allowed(403, json!({})),
        refused(Other, None),
    ));
    cases.push((
        "403 with a numeric reason".into(),
        not_allowed(403, json!({"reason": 5})),
        refused(Other, None),
    ));
    for (label, retry_after_ms, expected) in [
        ("1500", json!(1500), Some(1500)),
        ("1", json!(1), Some(1)),
        ("0", json!(0), None),
        ("-5", json!(-5), None),
        ("1.5", json!(1.5), None),
        ("a string", json!("1500"), None),
        ("null", Value::Null, None),
    ] {
        cases.push((
            format!("403 rate_limited, retry_after_ms {label}"),
            not_allowed(
                403,
                json!({"reason": "rate_limited", "retry_after_ms": retry_after_ms}),
            ),
            refused(RateLimited, expected),
        ));
    }
    // Not only on 403: the code decides, not the status.
    for status in [200, 201, 400, 401, 404, 409, 422, 500, 502, 503] {
        cases.push((
            format!("{status} download_not_allowed"),
            not_allowed(status, json!({"reason": "moderation"})),
            refused(Moderation, None),
        ));
    }
    cases.push((
        "200 rate_limited with retry_after_ms".into(),
        not_allowed(
            200,
            json!({"reason": "rate_limited", "retry_after_ms": 60000}),
        ),
        refused(RateLimited, Some(60000)),
    ));
    cases.push((
        "429 download_not_allowed with Retry-After".into(),
        with_header(
            not_allowed(
                429,
                json!({"reason": "rate_limited", "retry_after_ms": 60000}),
            ),
            "retry-after",
            "1",
        ),
        refused(RateLimited, Some(60000)),
    ));
    cases.push((
        "401 download_not_allowed with a challenge".into(),
        with_header(
            not_allowed(401, json!({"reason": "paywall"})),
            "www-authenticate",
            "Bearer error=\"invalid_token\"",
        ),
        refused(Paywall, None),
    ));
    cases.push((
        "302 download_not_allowed".into(),
        with_header(
            not_allowed(302, json!({"reason": "not_found"})),
            "location",
            CDN_URL,
        ),
        refused(NotFound, None),
    ));

    for (name, answer, expected) in cases {
        let meshy = MockMeshy::start().await;
        meshy.sign_in(3600);
        meshy.redeem_answers([answer, redeemed()]);
        meshy.token_answers([renewed("access-2")]);
        let failure = meshy.redeem().await.unwrap_err();
        assert_eq!(failure, expected, "{name}");
        assert_eq!(meshy.redeem_calls().len(), 1, "{name}: retried");
        assert_eq!(meshy.token_calls(), 0, "{name}: refreshed");
        assert_eq!(failure.code(), "download_not_allowed");
        assert!(!failure.retryable());
        assert!(!failure.message().contains("LEAK"), "{name}");
    }
    assert_eq!(
        [
            QuotaExhausted,
            Paywall,
            Moderation,
            NotFound,
            RateLimited,
            Other
        ]
        .map(DownloadRefusal::as_str),
        [
            "quota_exhausted",
            "paywall",
            "moderation",
            "not_found",
            "rate_limited",
            "other"
        ]
    );
}

/// A rate limit with a short `Retry-After` says how long to wait; the job
/// asks again, not the redeem.
#[tokio::test]
async fn a_rate_limit_names_its_wait_and_is_asked_once() {
    for secs in [1, 3, 10] {
        let meshy = MockMeshy::start().await;
        meshy.sign_in(3600);
        meshy.redeem_answers([
            with_header(
                text_answer(429, "slow down"),
                "retry-after",
                &secs.to_string(),
            ),
            redeemed(),
        ]);
        let failure = meshy.redeem().await.unwrap_err();
        assert_eq!(
            failure,
            RedeemFailure::Throttled {
                retry_after: Duration::from_secs(secs)
            }
        );
        assert_eq!(meshy.redeem_calls().len(), 1, "{secs}: asked once");
        assert_eq!(failure.code(), "download_failed");
        assert!(failure.retryable() && failure.is_temporary());
        assert_eq!(failure.retry_after(), Some(Duration::from_secs(secs)));
    }
    // A 429 with any other `Retry-After`, or none, waits as the job does.
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([json_answer(429, json!({"code": "rate_limited"}))]);
    let failure = meshy.redeem().await.unwrap_err();
    assert_eq!(failure, RedeemFailure::Unavailable);
    assert_eq!(failure.retry_after(), None);
    assert!(failure.is_temporary());
}

/// What the job tries again: only temporary failures.
#[test]
fn only_temporary_failures_are_asked_again() {
    use RedeemFailure::*;
    for failure in [
        NotLinked,
        ReauthRequired,
        AccountMismatch,
        TicketExpired,
        NoCommonFormat {
            available_formats: None,
        },
        DownloadNotAllowed {
            reason: DownloadRefusal::RateLimited,
            retry_after_ms: Some(1000),
        },
        Internal,
    ] {
        assert!(!failure.is_temporary(), "{failure:?}");
        assert_eq!(failure.retry_after(), None, "{failure:?}");
    }
}

/// What makes the job wait for a new sign-in: the account, and nothing
/// else.
#[test]
fn only_account_failures_wait_for_a_sign_in() {
    use RedeemFailure::*;
    for failure in [NotLinked, ReauthRequired, AccountMismatch] {
        assert!(failure.is_account_issue(), "{failure:?}");
        assert!(!failure.retryable(), "{failure:?}");
    }
    for failure in [
        TicketExpired,
        NoCommonFormat {
            available_formats: None,
        },
        DownloadNotAllowed {
            reason: DownloadRefusal::Other,
            retry_after_ms: None,
        },
        Unavailable,
        Throttled {
            retry_after: std::time::Duration::from_secs(2),
        },
        Internal,
    ] {
        assert!(!failure.is_account_issue(), "{failure:?}");
    }
}

#[tokio::test]
async fn a_401_refreshes_once_then_redeems_with_the_new_token() {
    let meshy = MockMeshy::start().await;
    meshy.sign_in(3600);
    meshy.redeem_answers([invalid_token(), redeemed()]);
    meshy.token_answers([renewed("access-2")]);

    assert_eq!(ready_asset(meshy.redeem().await).url, CDN_URL);
    let calls = meshy.redeem_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].authorization.as_deref(), Some("Bearer access-2"));
    assert_eq!(calls[0].body, calls[1].body, "the same ticket and formats");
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
    let redeem = tokio::spawn(async move { redeemer.redeem(TICKET, &formats()).await });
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

    assert_eq!(ready_asset(redeem.await.unwrap()).url, CDN_URL);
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
        // A rate-limited refresh names its wait like a rate-limited redeem.
        (
            "429 Retry-After 4",
            with_header(text_answer(429, "busy"), "retry-after", "4"),
            Throttled {
                retry_after: Duration::from_secs(4),
            },
            true,
        ),
        (
            "429 temporarily_unavailable Retry-After 10",
            with_header(
                json_answer(429, json!({"error": "temporarily_unavailable"})),
                "retry-after",
                "10",
            ),
            Throttled {
                retry_after: Duration::from_secs(10),
            },
            true,
        ),
        (
            "429 Retry-After 30",
            with_header(text_answer(429, "busy"), "retry-after", "30"),
            Unavailable,
            true,
        ),
        (
            "503 Retry-After 4",
            with_header(text_answer(503, "down"), "retry-after", "4"),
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
    // Signed out: not linked, rather than a sign-in to renew.
    let meshy = MockMeshy::start().await;
    meshy.redeem_answers([redeemed()]);
    assert_eq!(meshy.redeem().await, Err(RedeemFailure::NotLinked));
    assert!(meshy.redeem_calls().is_empty());
    assert_eq!(meshy.token_calls(), 0);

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

/// `MESHY_DCC_REDEEM_URL` moves the redeem only: the token and its refresh
/// stay the issuer's.
#[tokio::test]
async fn a_redeem_url_takes_the_redeem_and_the_issuer_keeps_the_refresh() {
    let issuer = MockMeshy::start().await;
    let redeem_host = MockMeshy::start().await;
    issuer.sign_in(3600);
    redeem_host.redeem_answers([invalid_token(), redeemed()]);
    issuer.token_answers([renewed("access-2")]);
    let url = RedeemUrl::parse(&format!("{}{REDEEM_PATH}", redeem_host.base)).unwrap();

    let asset = ready_asset(
        MeshyTicketRedeemer::new(issuer.store.clone())
            .with_redeem_url(Some(url))
            .redeem(TICKET, &formats())
            .await,
    );
    assert_eq!(asset.url, CDN_URL);
    assert!(issuer.redeem_calls().is_empty());
    assert_eq!(issuer.token_calls(), 1);
    assert_eq!(redeem_host.token_calls(), 0);
    let calls = redeem_host.redeem_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].authorization.as_deref(), Some("Bearer access-1"));
    assert_eq!(calls[1].authorization.as_deref(), Some("Bearer access-2"));
    assert_eq!(
        calls[1].body,
        json!({"ticket": TICKET, "formats": ["fbx", "obj", "glb"]})
    );
}

/// Neither `Debug` nor the logs of a redeem show the ticket, the token, the
/// download URL or the redeem address beyond its host.
#[tokio::test]
async fn a_redeem_logs_and_shows_no_ticket_token_or_address() {
    let issuer = MockMeshy::start().await;
    let redeem_host = MockMeshy::start().await;
    issuer.sign_in(3600);
    let mut animated = ready("glb", true);
    animated["animation_names"] = json!(["LEAK dance", "LEAK jump"]);
    redeem_host.redeem_answers([
        json_answer(200, animated),
        not_allowed(
            403,
            json!({"reason": "rate_limited", "retry_after_ms": 1500}),
        ),
        json_answer(
            422,
            json!({"code": "no_common_format", "available_formats": ["usdz"]}),
        ),
        text_answer(500, "LEAK"),
    ]);
    let redeemer = MeshyTicketRedeemer::new(issuer.store.clone()).with_redeem_url(Some(
        RedeemUrl::parse(&format!("{}{REDEEM_PATH}", redeem_host.base)).unwrap(),
    ));
    let shown = format!("{redeemer:?}");
    assert!(shown.contains("RedeemUrl(\"127.0.0.1\")"), "{shown}");

    let (logs, guard) = crate::test_logs::Logs::capture();
    let outcomes = [
        redeemer.redeem(TICKET, &formats()).await,
        redeemer.redeem(TICKET, &formats()).await,
        redeemer.redeem(TICKET, &formats()).await,
        redeemer.redeem(TICKET, &formats()).await,
    ];
    drop(guard);
    assert_eq!(redeem_host.redeem_calls().len(), 4);
    let logged = logs.text();
    assert!(logged.contains("download_not_allowed"), "{logged}");
    for outcome in &outcomes {
        shown_without_secrets(&format!("{outcome:?}"), &redeem_host.base);
    }
    shown_without_secrets(&shown, &redeem_host.base);
    shown_without_secrets(&logged, &redeem_host.base);
}

fn shown_without_secrets(shown: &str, redeem_base: &str) {
    let port = redeem_base.rsplit(':').next().unwrap();
    for secret in [
        TICKET,
        "access-1",
        "refresh-1",
        "s3cr3t",
        "import-tickets",
        "LEAK",
        "user-1",
    ] {
        assert!(!shown.contains(secret), "{secret}: {shown}");
    }
    assert!(!shown.contains(&format!(":{port}")), "{shown}");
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
async fn the_sign_in_comes_from_the_credential_file() {
    let meshy = MockMeshy::start().await;
    let redeemer = MeshyTicketRedeemer::new(meshy.store.clone());
    assert_eq!(redeemer.sign_in(), SignIn::SignedOut);
    meshy.sign_in(3600);
    assert_eq!(redeemer.sign_in(), meshy.store.sign_in());
    assert!(redeemer.sign_in().replaced(&SignIn::SignedOut));
    assert_eq!(meshy.redeem_calls().len() + meshy.token_calls(), 0);
}

/// Signed out while a refresh waited for the lock: not linked.
#[test]
fn a_sign_out_during_the_refresh_is_not_linked() {
    assert_eq!(
        refresh_failure(CloudError::NotSignedIn),
        RedeemFailure::NotLinked
    );
    assert_eq!(
        refresh_failure(CloudError::MissingRefreshToken),
        RedeemFailure::ReauthRequired
    );
    assert_eq!(
        refresh_failure(CloudError::ReauthRequired),
        RedeemFailure::ReauthRequired
    );
}

/// Checking the sign-in sends no ticket: a token that is not due answers
/// without the network, one that is due is renewed, and only what the user
/// has to fix by signing in is an account issue.
#[tokio::test]
async fn checking_the_sign_in_asks_for_no_ticket() {
    let meshy = MockMeshy::start().await;
    let check = async || {
        MeshyTicketRedeemer::new(meshy.store.clone())
            .check_sign_in()
            .await
    };
    assert_eq!(check().await, Err(RedeemFailure::NotLinked));

    meshy.sign_in(3600);
    assert_eq!(check().await, Ok(()));
    meshy.sign_in_at(&meshy.base, 3600, None);
    assert_eq!(check().await, Ok(()), "not due: no refresh token needed");
    assert_eq!(meshy.token_calls(), 0);

    meshy.sign_in_at(&meshy.base, 10, None);
    assert_eq!(check().await, Err(RedeemFailure::ReauthRequired));
    assert_eq!(meshy.token_calls(), 0);

    // Not known: the network, or a file that cannot be read.
    meshy.sign_in(10);
    meshy.token_answers([json_answer(503, json!({}))]);
    let failure = check().await.unwrap_err();
    assert!(!failure.is_account_issue(), "{failure:?}");
    assert_eq!(meshy.token_calls(), 1);

    meshy.token_answers([json_answer(
        200,
        json!({"access_token": "access-2", "refresh_token": "refresh-2", "expires_in": 3600}),
    )]);
    assert_eq!(check().await, Ok(()));
    assert_eq!(check().await, Ok(()), "renewed once");
    assert_eq!(meshy.token_calls(), 2);

    meshy.sign_in(10);
    meshy.token_answers([json_answer(400, json!({"error": "invalid_grant"}))]);
    assert_eq!(check().await, Err(RedeemFailure::ReauthRequired));
    assert_eq!(check().await, Err(RedeemFailure::ReauthRequired));
    assert_eq!(meshy.token_calls(), 3);

    std::fs::write(meshy.store.auth_path(), "{").unwrap();
    let failure = check().await.unwrap_err();
    assert!(!failure.is_account_issue(), "{failure:?}");
    assert!(meshy.redeem_calls().is_empty());
}
