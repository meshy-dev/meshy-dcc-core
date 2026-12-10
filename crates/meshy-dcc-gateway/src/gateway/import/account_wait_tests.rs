//! Waiting for a Meshy account (`awaiting_account`) and cancelling jobs.
//!
//! A ticket job whose redeem finds no usable account does not end: it waits
//! in the `awaiting_account` stage, with the reason in `account_issue`, for
//! a new sign-in on this computer, then redeems the same ticket again. The
//! wait reads the credential file only, a token refresh is not a new
//! sign-in, and a job waits ten minutes in all: from its first wait on,
//! except while Meshy prepares the file.
//!
//! A job can be cancelled until its import call starts: the job stops
//! waiting, asking Meshy and downloading, removes its staged files and
//! forgets its ticket.
//!
//! Every test redeems through the gateway's own account, with the
//! credentials in a temporary directory, at a local stand-in for Meshy's
//! redeem and token endpoints. Every test runs on the paused test clock; a
//! [`ClockTicker`] moves it on in 1 ms steps so that loopback answers are
//! read before a far timer fires.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::time::Instant;

use meshy_dcc_cloud::redeem::{REDEEM_PATH, RedeemFailure, TicketRedeemer};
use meshy_dcc_cloud::token_store::SignIn;

use crate::gateway::account::{AccountConfig, GatewayAccount};

use super::http::{import_cancel_routes, import_routes};
use super::service::ImportService;
use super::testing::{
    BLENDER_ID, ContractFixture, MockAnswer, MockHook, MockRedeemer, gateway_state, send, ticket,
};
use super::types::AssetSource;
use crate::gateway::state::GatewayState;

const PREFIX: &str = "/imports";

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn millis(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// How long after a new sign-in the ticket must be redeemed again.
const NEW_SIGN_IN_REACTION: Duration = Duration::from_secs(2);

/// How long a job waits for an account.
const ACCOUNT_WAIT: Duration = Duration::from_secs(600);

/// Moves the paused clock on in 1 ms steps while it lives, so that socket
/// I/O is seen before a far timer fires.
struct ClockTicker(tokio::task::JoinHandle<()>);

impl ClockTicker {
    fn start() -> Self {
        Self(tokio::spawn(async {
            loop {
                tokio::time::sleep(millis(1)).await;
            }
        }))
    }
}

impl Drop for ClockTicker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A scripted answer: status, headers, body, and how long it takes.
#[derive(Clone)]
struct Answer {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
    delay: Duration,
}

fn json_answer(status: u16, body: Value) -> Answer {
    Answer {
        status,
        headers: vec![("content-type", "application/json".into())],
        body: body.to_string(),
        delay: Duration::ZERO,
    }
}

fn delayed(mut answer: Answer, delay: Duration) -> Answer {
    answer.delay = delay;
    answer
}

fn preparing(retry_after_ms: u64) -> Answer {
    json_answer(
        200,
        json!({"status": "preparing", "retry_after_ms": retry_after_ms}),
    )
}

fn mismatch() -> Answer {
    json_answer(
        403,
        json!({"code": "ticket_account_mismatch", "message": "not your ticket"}),
    )
}

fn unauthorized() -> Answer {
    let mut answer = json_answer(401, json!({"message": "invalid token"}));
    answer
        .headers
        .push(("www-authenticate", "Bearer error=\"invalid_token\"".into()));
    answer
}

fn invalid_grant() -> Answer {
    json_answer(400, json!({"error": "invalid_grant"}))
}

fn renewed(access: &str) -> Answer {
    json_answer(
        200,
        json!({
            "access_token": access,
            "refresh_token": format!("{access}-refresh"),
            "token_type": "Bearer",
            "expires_in": 3600,
            "user_id": "user-a"
        }),
    )
}

/// One redeem request Meshy received.
#[derive(Clone, Debug)]
struct Redeem {
    ticket: String,
    formats: Value,
    bearer: String,
    at: Instant,
}

/// The scripted answers of the redeem and token endpoints. The last answer
/// of a script answers every request after it.
#[derive(Clone, Default)]
struct Script {
    redeem: Arc<Mutex<VecDeque<Answer>>>,
    token: Arc<Mutex<VecDeque<Answer>>>,
    redeems: Arc<Mutex<Vec<Redeem>>>,
    tokens: Arc<Mutex<usize>>,
}

fn next(script: &Mutex<VecDeque<Answer>>) -> Option<Answer> {
    let mut answers = script.lock();
    if answers.len() > 1 {
        answers.pop_front()
    } else {
        answers.front().cloned()
    }
}

async fn respond(answer: Option<Answer>) -> axum::response::Response {
    let Some(answer) = answer else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "script exhausted").into_response();
    };
    tokio::time::sleep(answer.delay).await;
    let mut response = (StatusCode::from_u16(answer.status).unwrap(), answer.body).into_response();
    for (name, value) in answer.headers {
        response.headers_mut().insert(name, value.parse().unwrap());
    }
    response
}

async fn redeem_route(
    State(script): State<Script>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_string();
    script.redeems.lock().push(Redeem {
        ticket: body["ticket"].as_str().unwrap_or_default().to_string(),
        formats: body["formats"].clone(),
        bearer,
        at: Instant::now(),
    });
    respond(next(&script.redeem)).await
}

async fn token_route(State(script): State<Script>) -> axum::response::Response {
    *script.tokens.lock() += 1;
    respond(next(&script.token)).await
}

/// Meshy's redeem and token endpoints, and an import service that redeems
/// there through a gateway account whose credentials live in `credentials`.
struct Meshy {
    script: Script,
    fx: ContractFixture,
    gs: GatewayState,
    service: ImportService,
    app: Router,
    credentials: tempfile::TempDir,
    issuer: String,
    _ticker: ClockTicker,
    _stop: tokio::sync::oneshot::Sender<()>,
    _dir: tempfile::TempDir,
}

/// The routes of `service` under [`PREFIX`], cancelling included.
fn routes(service: &ImportService) -> Router {
    Router::new().nest(
        PREFIX,
        import_routes(service.clone(), PREFIX, None)
            .merge(import_cancel_routes(service.clone(), PREFIX)),
    )
}

/// Write `value` as the credential file of `dir`, the way a sign-in does:
/// whole, by renaming.
fn write_auth(dir: &Path, value: &Value) {
    let tmp = dir.join(".auth.test.tmp");
    std::fs::write(&tmp, value.to_string()).unwrap();
    std::fs::rename(&tmp, dir.join("auth.json")).unwrap();
}

impl Meshy {
    /// Nobody is signed in.
    async fn start() -> Self {
        Self::start_with(|credentials| {
            Arc::new(GatewayAccount::new(AccountConfig {
                token_store_dir: Some(credentials.to_path_buf()),
                disable_env_api_key: true,
                ..AccountConfig::default()
            }))
        })
        .await
    }

    /// Redeeming with `redeemer`, whose sign-in and answers the test sets,
    /// instead of the gateway's account.
    async fn scripted(redeemer: Arc<MockRedeemer>) -> Self {
        Self::start_with(|_| redeemer).await
    }

    async fn start_with(redeemer: impl FnOnce(&Path) -> Arc<dyn TicketRedeemer>) -> Self {
        let script = Script::default();
        let (port, stop) = super::testing::spawn(
            Router::new()
                .route(REDEEM_PATH, post(redeem_route))
                .route("/openapi/oauth/token", post(token_route))
                .with_state(script.clone()),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let credentials = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let fx = ContractFixture::start(&gs).await;
        let service = fx
            .import_service(&gs)
            .with_ticket_redeemer(redeemer(credentials.path()));
        let app = routes(&service);
        Self {
            script,
            fx,
            gs,
            service,
            app,
            credentials,
            issuer: format!("http://127.0.0.1:{port}"),
            _ticker: ClockTicker::start(),
            _stop: stop,
            _dir: dir,
        }
    }

    /// Credentials of the sign-in `sign_in` at `generation`: `access` valid
    /// for `expires_in` seconds, and a refresh token unless `refresh` is
    /// `None`.
    fn credentials_json(
        &self,
        sign_in: &str,
        generation: u64,
        access: &str,
        refresh: Option<&str>,
        expires_in: i64,
    ) -> Value {
        let now = meshy_dcc_cloud::token_store::now_unix_secs();
        let mut creds = json!({
            "region": "global",
            "issuer": self.issuer,
            "mcp_resource": format!("{}/mcp", self.issuer),
            "client_id": meshy_dcc_cloud::OAUTH_CLIENT_ID,
            "access_token": access,
            "token_type": "Bearer",
            "expires_at": now.saturating_add_signed(expires_in),
            "generation": generation,
            "updated_at": now,
            "user_id": format!("user-{sign_in}"),
            "sign_in_id": format!("sign-in-{sign_in}"),
        });
        if let Some(refresh) = refresh {
            creds["refresh_token"] = json!(refresh);
        }
        creds
    }

    /// A new sign-in `sign_in` (its access token is `access-<sign_in>`).
    fn sign_in(&self, sign_in: &str, generation: u64) {
        let access = format!("access-{sign_in}");
        let refresh = format!("refresh-{sign_in}");
        write_auth(
            self.credentials.path(),
            &self.credentials_json(sign_in, generation, &access, Some(&refresh), 3600),
        );
    }

    /// The credentials of sign-in `sign_in` stored without its name, as an
    /// earlier release stored them.
    fn sign_in_unnamed(&self, sign_in: &str, generation: u64) {
        let access = format!("access-{sign_in}");
        let refresh = format!("refresh-{sign_in}");
        let mut creds = self.credentials_json(sign_in, generation, &access, Some(&refresh), 3600);
        creds.as_object_mut().unwrap().remove("sign_in_id");
        write_auth(self.credentials.path(), &creds);
    }

    /// The sign-in `sign_in` with its tokens refreshed: a new access token
    /// and generation, the same sign-in.
    fn refresh(&self, sign_in: &str, generation: u64) {
        let access = format!("access-{sign_in}-refreshed-{generation}");
        write_auth(
            self.credentials.path(),
            &self.credentials_json(sign_in, generation, &access, Some("refresh-2"), 3600),
        );
    }

    fn write_marker(&self) {
        write_auth(
            self.credentials.path(),
            &json!({"reauth_required": true, "region": "global", "generation": 4}),
        );
    }

    /// The fixture's Blender closes.
    fn close_blender(&self) {
        self.gs
            .registry
            .deregister(&meshy_dcc_transport::discovery::types::ServiceKey {
                dcc_type: "blender".into(),
                instance_id: uuid::Uuid::parse_str(BLENDER_ID).unwrap(),
            })
            .unwrap();
    }

    fn redeem_answers(&self, answers: impl IntoIterator<Item = Answer>) {
        self.script.redeem.lock().extend(answers);
    }

    fn token_answers(&self, answers: impl IntoIterator<Item = Answer>) {
        self.script.token.lock().extend(answers);
    }

    fn redeems(&self) -> Vec<Redeem> {
        self.script.redeems.lock().clone()
    }

    fn tokens(&self) -> usize {
        *self.script.tokens.lock()
    }

    fn ready(&self, path: &str) -> Answer {
        json_answer(
            200,
            json!({
                "status": "ready",
                "url": self.fx.cdn_url(path),
                "format": "glb",
                "animation": false,
                "file_name": "model.glb",
                "url_expires_at": "2026-12-08T12:00:00Z"
            }),
        )
    }

    /// Submit a Blender import of ticket `n` named `name`; returns the job ID.
    async fn submit(&self, n: u32, name: &str) -> String {
        let (status, accepted) = send(
            &self.app,
            Method::POST,
            &format!("{PREFIX}/import"),
            Some(&json!({"dcc_type": "blender", "ticket": ticket(n), "name": name})),
        )
        .await;
        assert_eq!(status, 202, "{accepted}");
        accepted["job_id"].as_str().unwrap().to_string()
    }

    async fn job(&self, job_id: &str) -> Value {
        send(
            &self.app,
            Method::GET,
            &format!("{PREFIX}/jobs/{job_id}"),
            None,
        )
        .await
        .1
    }

    async fn cancel(&self, job_id: &str, body: Option<&Value>) -> (u16, Value) {
        send(
            &self.app,
            Method::POST,
            &format!("{PREFIX}/jobs/{job_id}/cancel"),
            body,
        )
        .await
    }

    /// Poll job `job_id` every 100 ms until `done` holds for it.
    async fn wait_for(&self, job_id: &str, done: impl Fn(&Value) -> bool) -> Value {
        let give_up = Instant::now() + secs(3600);
        loop {
            let job = self.job(job_id).await;
            if done(&job) {
                return job;
            }
            assert!(Instant::now() < give_up, "job {job_id}: {job}");
            tokio::time::sleep(millis(100)).await;
        }
    }

    /// Wait until job `job_id` waits for an account.
    async fn awaiting(&self, job_id: &str) -> Value {
        self.wait_for(job_id, |job| {
            job["stage"] == "awaiting_account" || job["status"] != "running"
        })
        .await
    }

    /// Wait until job `job_id` ends.
    async fn settle(&self, job_id: &str) -> Value {
        self.wait_for(job_id, |job| job["status"] != "running")
            .await
    }

    /// Whether the job still holds its ticket.
    fn holds_ticket(&self, job_id: &str) -> bool {
        let job = self.service.jobs().get(job_id).expect("job");
        match &job.request.source {
            AssetSource::Ticket(ticket) => ticket.peek().is_some(),
            AssetSource::Url { .. } => false,
        }
    }
}

/// The fixture's Blender connector declares these formats.
fn blender_formats() -> Value {
    json!(["glb", "fbx"])
}

/// A job waiting for an account: still running, in the `awaiting_account`
/// stage, with `issue`.
fn assert_waiting(job: &Value, issue: &str, name: &str) {
    assert_eq!(job["status"], "running", "{name}: {job}");
    assert_eq!(job["stage"], "awaiting_account", "{name}: {job}");
    assert_eq!(job["account_issue"], issue, "{name}: {job}");
    assert!(job.get("code").is_none(), "{name}: {job}");
}

// ── Entering the wait ───────────────────────────────────────────────────────

/// Without credentials the job waits as `account_not_linked` and Meshy is
/// not asked; a sign-in lets it redeem the ticket within two seconds and
/// import it.
#[tokio::test(start_paused = true)]
async fn without_credentials_the_job_waits_and_meshy_is_not_asked() {
    let meshy = Meshy::start().await;
    meshy.redeem_answers([meshy.ready("/hero.glb")]);
    let job_id = meshy.submit(1, "Hero").await;

    let job = meshy.awaiting(&job_id).await;
    assert_waiting(&job, "account_not_linked", "no credentials");
    tokio::time::sleep(secs(30)).await;
    assert_waiting(&meshy.job(&job_id).await, "account_not_linked", "later");
    assert!(meshy.redeems().is_empty(), "Meshy was asked");
    assert_eq!(meshy.tokens(), 0);
    assert!(
        meshy.service.is_busy(),
        "a waiting job keeps the gateway busy"
    );
    assert!((meshy.service.activity_probe())());

    let signed_in = Instant::now();
    meshy.sign_in("a", 1);
    let job = meshy.settle(&job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert!(job.get("account_issue").is_none(), "{job}");
    let redeems = meshy.redeems();
    assert_eq!(redeems.len(), 1);
    assert!(
        redeems[0].at - signed_in <= NEW_SIGN_IN_REACTION,
        "redeemed {:?} after the sign-in",
        redeems[0].at - signed_in
    );
    assert_eq!(redeems[0].ticket, ticket(1));
    assert_eq!(redeems[0].formats, blender_formats());
    assert_eq!(redeems[0].bearer, "access-a");
    assert_eq!(meshy.fx.adapter_calls().len(), 1);
}

/// Every way a sign-in can be no longer valid waits as
/// `account_reauth_required`: the reauth marker, an expiring token without
/// a refresh token, a refresh Meshy refuses (`invalid_grant`), and a redeem
/// still refused after a refresh. A new sign-in continues the import.
#[tokio::test(start_paused = true)]
async fn a_sign_in_that_is_no_longer_valid_waits_for_a_new_one() {
    struct Case {
        name: &'static str,
        setup: fn(&Meshy),
        redeems_before: usize,
        tokens: usize,
    }
    let cases = [
        Case {
            name: "the reauth marker",
            setup: |meshy| meshy.write_marker(),
            redeems_before: 0,
            tokens: 0,
        },
        Case {
            name: "no refresh token",
            setup: |meshy| {
                write_auth(
                    meshy.credentials.path(),
                    &meshy.credentials_json("a", 1, "access-a", None, 10),
                );
            },
            redeems_before: 0,
            tokens: 0,
        },
        Case {
            name: "refresh refused",
            setup: |meshy| {
                write_auth(
                    meshy.credentials.path(),
                    &meshy.credentials_json("a", 1, "access-a", Some("refresh-a"), 10),
                );
                meshy.token_answers([invalid_grant()]);
            },
            redeems_before: 0,
            tokens: 1,
        },
        Case {
            name: "401 after a refresh",
            setup: |meshy| {
                meshy.sign_in("a", 1);
                meshy.token_answers([renewed("access-a2")]);
                meshy.redeem_answers([unauthorized(), unauthorized()]);
            },
            redeems_before: 2,
            tokens: 1,
        },
    ];
    for case in cases {
        let meshy = Meshy::start().await;
        (case.setup)(&meshy);
        let job_id = meshy.submit(2, "Hero").await;
        let job = meshy.awaiting(&job_id).await;
        assert_waiting(&job, "account_reauth_required", case.name);
        tokio::time::sleep(secs(30)).await;
        assert_waiting(
            &meshy.job(&job_id).await,
            "account_reauth_required",
            case.name,
        );
        assert_eq!(meshy.redeems().len(), case.redeems_before, "{}", case.name);
        assert_eq!(meshy.tokens(), case.tokens, "{}", case.name);

        // The answers after the new sign-in.
        meshy.script.redeem.lock().clear();
        meshy.redeem_answers([meshy.ready("/hero.glb")]);
        meshy.sign_in("b", 9);
        let job = meshy.settle(&job_id).await;
        assert_eq!(job["status"], "ok", "{}: {job}", case.name);
        let redeems = meshy.redeems();
        assert_eq!(redeems.len(), case.redeems_before + 1, "{}", case.name);
        let last = redeems.last().unwrap();
        assert_eq!(last.bearer, "access-b", "{}", case.name);
        assert_eq!(last.ticket, ticket(2), "{}", case.name);
        assert_eq!(last.formats, blender_formats(), "{}", case.name);
    }
}

/// Meshy saying the ticket is another account's waits as
/// `account_mismatch`; a sign-in to the right account redeems the same
/// ticket with the same formats. The issue follows the latest redeem.
#[tokio::test(start_paused = true)]
async fn another_accounts_ticket_waits_for_the_right_account() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);
    meshy.redeem_answers([mismatch()]);
    let job_id = meshy.submit(3, "Hero").await;
    let job = meshy.awaiting(&job_id).await;
    assert_waiting(&job, "account_mismatch", "account A");
    assert_eq!(meshy.redeems().len(), 1);

    // Signed in again, to an account whose sign-in Meshy then refuses: the
    // issue is the latest one.
    meshy.script.redeem.lock().clear();
    meshy.redeem_answers([unauthorized()]);
    meshy.token_answers([invalid_grant()]);
    meshy.sign_in("b", 2);
    let job = meshy
        .wait_for(&job_id, |job| {
            job["account_issue"] == "account_reauth_required" || job["status"] != "running"
        })
        .await;
    assert_waiting(&job, "account_reauth_required", "account B");
    assert_eq!(meshy.redeems().len(), 2);

    meshy.script.redeem.lock().clear();
    meshy.redeem_answers([meshy.ready("/hero.glb")]);
    meshy.sign_in("c", 5);
    let job = meshy.settle(&job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    let redeems = meshy.redeems();
    assert_eq!(redeems.len(), 3);
    assert_eq!(redeems[2].bearer, "access-c");
    for redeem in &redeems {
        assert_eq!(redeem.ticket, ticket(3));
        assert_eq!(redeem.formats, blender_formats());
    }
}

/// A sign-in that has to be renewed is not sent to Meshy: the job waits as
/// `account_reauth_required` without asking, as without credentials. (A
/// sign-in made between reading the credentials and redeeming would
/// otherwise be redeemed twice.)
#[tokio::test(start_paused = true)]
async fn a_sign_in_to_renew_is_not_sent_to_meshy() {
    let redeemer = MockRedeemer::signed_in();
    redeemer.set_sign_in(SignIn::ReauthRequired);
    let meshy = Meshy::scripted(redeemer.clone()).await;
    redeemer.answer(&ticket(44), MockAnswer::Url(meshy.fx.cdn_url("/hero.glb")));
    let job_id = meshy.submit(44, "Hero").await;
    assert_waiting(
        &meshy.awaiting(&job_id).await,
        "account_reauth_required",
        "renew",
    );
    tokio::time::sleep(secs(5)).await;
    assert!(redeemer.redeems().is_empty(), "Meshy was asked");

    redeemer.set_sign_in(signed_in("sign-in-2"));
    let job = meshy.settle(&job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(redeemer.redeems().len(), 1);
}

/// Credentials stored without a sign-in name (by an earlier release) that
/// Meshy refuses even after a refresh wait as `account_reauth_required`.
/// The refresh names them once, so refreshing is not taken for a new
/// sign-in over and over: Meshy is asked a few times, not in a loop.
#[tokio::test(start_paused = true)]
async fn refreshing_unnamed_credentials_does_not_redeem_in_a_loop() {
    let meshy = Meshy::start().await;
    meshy.sign_in_unnamed("a", 1);
    meshy.redeem_answers([unauthorized()]);
    meshy.token_answers([renewed("access-a2")]);
    let job_id = meshy.submit(46, "Hero").await;
    assert_waiting(
        &meshy.awaiting(&job_id).await,
        "account_reauth_required",
        "start",
    );
    tokio::time::sleep(secs(30)).await;
    assert_waiting(
        &meshy.job(&job_id).await,
        "account_reauth_required",
        "30 s on",
    );
    let (redeems, tokens) = (meshy.redeems().len(), meshy.tokens());
    assert!(
        redeems <= 4 && tokens <= 2,
        "Meshy was asked {redeems} times, with {tokens} refreshes"
    );
}

// ── Noticing a new sign-in ──────────────────────────────────────────────────

/// A token refresh is not a new sign-in: the job keeps waiting without
/// asking Meshy. A new sign-in is noticed within two seconds.
#[tokio::test(start_paused = true)]
async fn a_token_refresh_is_not_a_new_sign_in() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);
    meshy.redeem_answers([mismatch()]);
    let job_id = meshy.submit(4, "Hero").await;
    assert_waiting(&meshy.awaiting(&job_id).await, "account_mismatch", "start");

    for generation in 2..5 {
        meshy.refresh("a", generation);
        tokio::time::sleep(secs(20)).await;
    }
    assert_waiting(&meshy.job(&job_id).await, "account_mismatch", "refreshed");
    assert_eq!(meshy.redeems().len(), 1, "a refresh asked Meshy again");

    meshy.script.redeem.lock().clear();
    meshy.redeem_answers([meshy.ready("/hero.glb")]);
    let signed_in = Instant::now();
    meshy.sign_in("b", 5);
    let job = meshy.settle(&job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    let redeems = meshy.redeems();
    assert_eq!(redeems.len(), 2);
    let reaction = redeems[1].at - signed_in;
    assert!(
        reaction <= NEW_SIGN_IN_REACTION,
        "redeemed {reaction:?} after the sign-in"
    );
}

/// Signing out and in again is a new sign-in, even when the new
/// credentials start the generations over.
#[tokio::test(start_paused = true)]
async fn signing_out_and_in_again_is_a_new_sign_in() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);
    meshy.redeem_answers([mismatch()]);
    let job_id = meshy.submit(5, "Hero").await;
    assert_waiting(&meshy.awaiting(&job_id).await, "account_mismatch", "start");

    std::fs::remove_file(meshy.credentials.path().join("auth.json")).unwrap();
    tokio::time::sleep(secs(5)).await;
    assert_eq!(meshy.redeems().len(), 1, "signing out is no sign-in");
    meshy.script.redeem.lock().clear();
    meshy.redeem_answers([meshy.ready("/hero.glb")]);
    meshy.sign_in("b", 1);
    let job = meshy.settle(&job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(meshy.redeems().len(), 2);
}

// ── The ten minutes ─────────────────────────────────────────────────────────

/// The wait ends ten minutes after it began, with the current issue as the
/// code: redeeming again after new sign-ins does not start it over.
#[tokio::test(start_paused = true)]
async fn the_ten_minutes_are_not_started_over_by_redeeming_again() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);
    meshy.redeem_answers([mismatch()]);
    let job_id = meshy.submit(6, "Hero").await;
    assert_waiting(&meshy.awaiting(&job_id).await, "account_mismatch", "start");
    let began = meshy.redeems()[0].at;

    tokio::time::sleep_until(began + secs(4 * 60)).await;
    meshy.sign_in("b", 2);
    tokio::time::sleep_until(began + secs(8 * 60)).await;
    meshy.sign_in("c", 3);
    tokio::time::sleep_until(began + secs(8 * 60) + secs(5)).await;
    assert_eq!(meshy.redeems().len(), 3, "each new sign-in redeems again");
    assert_waiting(&meshy.job(&job_id).await, "account_mismatch", "8 minutes");

    let job = meshy.settle(&job_id).await;
    let ended = Instant::now();
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "account_mismatch", "{job}");
    assert_eq!(job["stage"], "awaiting_account", "{job}");
    assert_eq!(job["retryable"], false, "{job}");
    assert!(job.get("account_issue").is_none(), "{job}");
    let waited = ended - began;
    assert!(
        waited >= ACCOUNT_WAIT && waited < ACCOUNT_WAIT + secs(2),
        "the wait ended after {waited:?}"
    );
    assert!(!meshy.holds_ticket(&job_id), "an ended job keeps no ticket");

    meshy.sign_in("d", 4);
    tokio::time::sleep(secs(60)).await;
    assert_eq!(meshy.redeems().len(), 3, "an ended job asked Meshy");
    assert!(!meshy.service.is_busy());
}

/// Each issue ends the job with its own code after ten minutes; a job that
/// never had credentials never asked Meshy.
#[tokio::test(start_paused = true)]
async fn the_wait_ends_with_the_current_issue() {
    let signed_out: fn(&Meshy) = |_| {};
    let marker: fn(&Meshy) = |meshy| meshy.write_marker();
    for (issue, setup) in [
        ("account_not_linked", signed_out),
        ("account_reauth_required", marker),
    ] {
        let meshy = Meshy::start().await;
        setup(&meshy);
        let submitted = Instant::now();
        let job_id = meshy.submit(7, "Hero").await;
        let job = meshy.settle(&job_id).await;
        assert_eq!(job["code"], issue, "{job}");
        assert_eq!(job["stage"], "awaiting_account", "{job}");
        assert_eq!(job["retryable"], false, "{job}");
        let waited = submitted.elapsed();
        assert!(
            waited >= ACCOUNT_WAIT && waited < ACCOUNT_WAIT + secs(2),
            "{issue}: ended after {waited:?}"
        );
        assert!(meshy.redeems().is_empty(), "{issue}");
    }
}

/// A ticket that expired meanwhile ends the job when it is redeemed again.
#[tokio::test(start_paused = true)]
async fn a_ticket_that_expired_while_waiting_ends_the_job() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);
    meshy.redeem_answers([
        mismatch(),
        json_answer(404, json!({"code": "ticket_not_found"})),
    ]);
    let job_id = meshy.submit(8, "Hero").await;
    assert_waiting(&meshy.awaiting(&job_id).await, "account_mismatch", "start");
    tokio::time::sleep(secs(9 * 60)).await;
    meshy.sign_in("b", 2);
    let job = meshy.settle(&job_id).await;
    assert_eq!(job["code"], "ticket_expired", "{job}");
    assert_eq!(job["retryable"], true, "{job}");
    assert_eq!(meshy.redeems().len(), 2);
}

/// The sign-in a test makes with a [`MockRedeemer`].
fn signed_in(id: &str) -> SignIn {
    SignIn::SignedIn { id: id.to_string() }
}

/// The wait ends with the issue of the latest redeem: a new sign-in that
/// Meshy then finds no longer valid turns `account_mismatch` into
/// `account_reauth_required`, and the job ends with that.
#[tokio::test(start_paused = true)]
async fn the_wait_ends_with_the_latest_issue() {
    let redeemer = MockRedeemer::signed_in();
    let meshy = Meshy::scripted(redeemer.clone()).await;
    redeemer.script(
        &ticket(45),
        [
            MockAnswer::Fail(RedeemFailure::AccountMismatch),
            MockAnswer::Fail(RedeemFailure::ReauthRequired),
        ],
    );
    let job_id = meshy.submit(45, "Hero").await;
    assert_waiting(&meshy.awaiting(&job_id).await, "account_mismatch", "start");
    let began = redeemer.redeems()[0].at;
    tokio::time::sleep_until(began + secs(3 * 60)).await;
    redeemer.set_sign_in(signed_in("sign-in-2"));
    let job = meshy
        .wait_for(&job_id, |job| job["account_issue"] != "account_mismatch")
        .await;
    assert_waiting(&job, "account_reauth_required", "after the sign-in");

    let job = meshy.settle(&job_id).await;
    assert_eq!(job["code"], "account_reauth_required", "{job}");
    assert_eq!(job["stage"], "awaiting_account", "{job}");
    assert_eq!(job["retryable"], false, "{job}");
    let waited = Instant::now() - began;
    assert!(
        waited >= ACCOUNT_WAIT && waited < ACCOUNT_WAIT + secs(2),
        "the wait ended after {waited:?}"
    );
    assert_eq!(redeemer.redeems().len(), 2);
}

/// The ten minutes are the job's in all: they run from its first wait,
/// stop while Meshy prepares the file, and an account problem while
/// preparing waits on what is left. Four minutes waited and eight
/// preparing leave six minutes for a 401 after them: not none, not ten.
#[tokio::test(start_paused = true)]
async fn the_ten_minutes_stop_while_meshy_prepares_and_go_on_after() {
    let redeemer = MockRedeemer::signed_in();
    let meshy = Meshy::scripted(redeemer.clone()).await;
    redeemer.script(
        &ticket(40),
        std::iter::once(MockAnswer::Fail(RedeemFailure::AccountMismatch))
            .chain(std::iter::repeat_n(MockAnswer::Preparing(secs(2)), 240))
            .chain([MockAnswer::Fail(RedeemFailure::ReauthRequired)]),
    );
    let job_id = meshy.submit(40, "Hero").await;
    assert_waiting(
        &meshy.awaiting(&job_id).await,
        "account_mismatch",
        "first wait",
    );
    let began = redeemer.redeems()[0].at;

    tokio::time::sleep_until(began + secs(4 * 60)).await;
    redeemer.set_sign_in(signed_in("sign-in-2"));
    let job = meshy
        .wait_for(&job_id, |job| job["stage"] != "awaiting_account")
        .await;
    assert_eq!(job["stage"], "preparing", "{job}");
    let job = meshy.awaiting(&job_id).await;
    assert_waiting(&job, "account_reauth_required", "second wait");
    let redeems = redeemer.redeems();
    assert_eq!(redeems.len(), 242);
    let again = redeems[241].at;
    assert!(again - began >= secs(12 * 60), "{:?}", again - began);

    tokio::time::sleep_until(again + secs(6 * 60) - secs(5)).await;
    assert_waiting(
        &meshy.job(&job_id).await,
        "account_reauth_required",
        "five seconds before the six minutes",
    );
    let job = meshy.settle(&job_id).await;
    let waited = Instant::now() - again;
    assert_eq!(job["code"], "account_reauth_required", "{job}");
    assert_eq!(job["stage"], "awaiting_account", "{job}");
    assert!(
        waited > secs(6 * 60) - secs(2) && waited < secs(6 * 60) + secs(1),
        "the second wait ended after {waited:?}"
    );
    assert_eq!(redeemer.redeems().len(), 242);
}

/// Redeeming again counts toward the ten minutes, until Meshy prepares the
/// file. An account problem with none of them left ends the job at once,
/// with that issue.
#[tokio::test(start_paused = true)]
async fn with_the_ten_minutes_used_up_an_account_problem_ends_the_job_at_once() {
    let redeemer = MockRedeemer::signed_in();
    let meshy = Meshy::scripted(redeemer.clone()).await;
    // The redeem after the new sign-in takes 30 seconds: past the ten
    // minutes. A minute of preparing, then the wrong account again.
    let slow = MockAnswer::After(secs(30), Box::new(MockAnswer::Preparing(secs(2))));
    redeemer.script(
        &ticket(41),
        [MockAnswer::Fail(RedeemFailure::AccountMismatch), slow]
            .into_iter()
            .chain(std::iter::repeat_n(MockAnswer::Preparing(secs(2)), 29))
            .chain([MockAnswer::Fail(RedeemFailure::AccountMismatch)]),
    );
    let job_id = meshy.submit(41, "Hero").await;
    assert_waiting(
        &meshy.awaiting(&job_id).await,
        "account_mismatch",
        "first wait",
    );
    let began = redeemer.redeems()[0].at;
    tokio::time::sleep_until(began + secs(9 * 60 + 50)).await;
    redeemer.set_sign_in(signed_in("sign-in-2"));

    let job = meshy.settle(&job_id).await;
    let ended = Instant::now();
    assert_eq!(job["code"], "account_mismatch", "{job}");
    assert_eq!(job["stage"], "awaiting_account", "{job}");
    assert_eq!(job["retryable"], false, "{job}");
    let redeems = redeemer.redeems();
    assert_eq!(redeems.len(), 32);
    let last = redeems[31].at;
    assert!(
        ended - last < secs(1),
        "the job waited {:?} more for an account",
        ended - last
    );
}

/// The five minutes to redeem and download are the job's: redeeming again
/// after a new sign-in goes on with what is left of them. Neither Meshy
/// preparing the file nor the wait for an account counts toward them.
#[tokio::test(start_paused = true)]
async fn the_five_minutes_to_download_go_on_after_a_wait_for_an_account() {
    let redeemer = MockRedeemer::signed_in();
    let meshy = Meshy::scripted(redeemer.clone()).await;
    // 100 s redeeming, a minute of preparing, the wrong account; after the
    // new sign-in Meshy never answers.
    let slow = MockAnswer::After(secs(100), Box::new(MockAnswer::Preparing(secs(2))));
    redeemer.script(
        &ticket(47),
        std::iter::once(slow)
            .chain(std::iter::repeat_n(MockAnswer::Preparing(secs(2)), 29))
            .chain([
                MockAnswer::Fail(RedeemFailure::AccountMismatch),
                MockAnswer::Hang,
            ]),
    );
    let job_id = meshy.submit(47, "Hero").await;
    assert_waiting(
        &meshy.awaiting(&job_id).await,
        "account_mismatch",
        "the wait",
    );
    tokio::time::sleep(secs(8 * 60)).await;
    redeemer.set_sign_in(signed_in("sign-in-2"));

    let job = meshy.settle(&job_id).await;
    let ended = Instant::now();
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["stage"], "downloading", "{job}");
    assert_eq!(job["details"]["stage"], "redeem", "{job}");
    let redeems = redeemer.redeems();
    assert_eq!(redeems.len(), 32);
    let again = redeems[31].at;
    assert!(
        ended - again > secs(198) && ended - again < secs(202),
        "the redeem after the sign-in had {:?}",
        ended - again
    );
}

/// The download after a wait for an account has what is left of the five
/// minutes too: one that never ends stops the job then, at the fetch.
#[tokio::test(start_paused = true)]
async fn a_download_after_a_wait_for_an_account_has_what_is_left_of_the_five_minutes() {
    let redeemer = MockRedeemer::signed_in();
    let meshy = Meshy::scripted(redeemer.clone()).await;
    // 100 s redeeming, the wrong account; after the new sign-in the file is
    // ready at once, and its download never ends.
    let slow = MockAnswer::After(
        secs(100),
        Box::new(MockAnswer::Fail(RedeemFailure::AccountMismatch)),
    );
    redeemer.script(
        &ticket(50),
        [slow, MockAnswer::Url(meshy.fx.cdn_url("/hang.glb"))],
    );
    let job_id = meshy.submit(50, "Hero").await;
    assert_waiting(
        &meshy.awaiting(&job_id).await,
        "account_mismatch",
        "the wait",
    );
    tokio::time::sleep(secs(8 * 60)).await;
    redeemer.set_sign_in(signed_in("sign-in-2"));

    let job = meshy.settle(&job_id).await;
    let ended = Instant::now();
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["stage"], "downloading", "{job}");
    assert_eq!(job["details"], json!({"stage": "fetch"}), "{job}");
    let redeems = redeemer.redeems();
    assert_eq!(redeems.len(), 2);
    let again = redeems[1].at;
    assert!(
        ended - again > secs(198) && ended - again < secs(202),
        "the download after the sign-in had {:?}",
        ended - again
    );
    assert_eq!(meshy.fx.cdn_requests_to("/hang.glb"), 1);
}

/// A wait for an account that began as the five minutes ran out leaves no
/// time to redeem: after the new sign-in the job ends without asking Meshy
/// again.
#[tokio::test(start_paused = true)]
async fn with_the_five_minutes_used_up_nothing_is_redeemed_after_a_wait() {
    let redeemer = MockRedeemer::signed_in();
    let meshy = Meshy::scripted(redeemer.clone()).await;
    let at_the_limit = MockAnswer::After(
        secs(300),
        Box::new(MockAnswer::Fail(RedeemFailure::AccountMismatch)),
    );
    redeemer.script(&ticket(51), [at_the_limit, MockAnswer::Hang]);
    let job_id = meshy.submit(51, "Hero").await;
    assert_waiting(
        &meshy.awaiting(&job_id).await,
        "account_mismatch",
        "the wait",
    );
    tokio::time::sleep(secs(60)).await;
    redeemer.set_sign_in(signed_in("sign-in-2"));

    let job = meshy.settle(&job_id).await;
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["details"], json!({"stage": "redeem"}), "{job}");
    assert_eq!(redeemer.redeems().len(), 1, "a redeem with no time left");
}

/// The two retries after temporary redeem or download failures are the
/// job's too: a new sign-in does not give them back. Two 503s use them up,
/// then the ticket is another account's; after the new sign-in one more 503
/// ends the job, and Meshy is not asked again.
#[tokio::test(start_paused = true)]
async fn a_new_sign_in_does_not_give_back_the_retries() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);
    let unavailable = json_answer(503, json!({"code": "unavailable"}));
    meshy.redeem_answers([unavailable.clone(), unavailable.clone(), mismatch()]);
    let job_id = meshy.submit(52, "Hero").await;
    assert_waiting(
        &meshy.awaiting(&job_id).await,
        "account_mismatch",
        "the wait",
    );
    assert_eq!(meshy.redeems().len(), 3);

    meshy.script.redeem.lock().clear();
    meshy.redeem_answers([unavailable, meshy.ready("/hero.glb")]);
    meshy.sign_in("b", 2);
    let job = meshy.settle(&job_id).await;
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["details"], json!({"stage": "redeem"}), "{job}");
    let redeems = meshy.redeems();
    assert_eq!(redeems.len(), 4, "no retry after the new sign-in");
    assert_eq!(redeems[3].bearer, "access-b");
    assert_eq!(meshy.fx.cdn_requests_to("/hero.glb"), 0);
}

/// The download shares them: with both used up by the redeem before the
/// wait, a CDN that fails once after the new sign-in ends the job at the
/// fetch, without fetching again.
#[tokio::test(start_paused = true)]
async fn a_new_sign_in_does_not_give_back_the_retries_for_the_download() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);
    let unavailable = json_answer(503, json!({"code": "unavailable"}));
    meshy.redeem_answers([unavailable.clone(), unavailable, mismatch()]);
    let job_id = meshy.submit(53, "Hero").await;
    assert_waiting(
        &meshy.awaiting(&job_id).await,
        "account_mismatch",
        "the wait",
    );

    meshy.script.redeem.lock().clear();
    // The CDN fails twice, then serves the file.
    meshy.redeem_answers([meshy.ready("/flaky.glb")]);
    meshy.sign_in("b", 2);
    let job = meshy.settle(&job_id).await;
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["details"], json!({"stage": "fetch"}), "{job}");
    assert_eq!(meshy.redeems().len(), 4);
    assert_eq!(meshy.fx.cdn_requests_to("/flaky.glb"), 1);
}

/// A sign-in made after the last look at the credentials, just before the
/// ten minutes run out, is still redeemed.
#[tokio::test(start_paused = true)]
async fn a_sign_in_just_before_the_ten_minutes_run_out_is_redeemed() {
    let redeemer = MockRedeemer::signed_in();
    let meshy = Meshy::scripted(redeemer.clone()).await;
    redeemer.script(
        &ticket(42),
        [
            MockAnswer::Fail(RedeemFailure::AccountMismatch),
            MockAnswer::Url(meshy.fx.cdn_url("/hero.glb")),
        ],
    );
    let job_id = meshy.submit(42, "Hero").await;
    assert_waiting(&meshy.awaiting(&job_id).await, "account_mismatch", "start");
    let began = redeemer.redeems()[0].at;
    // The credentials are read every half second from the start of the wait.
    tokio::time::sleep_until(began + ACCOUNT_WAIT - millis(300)).await;
    redeemer.set_sign_in(signed_in("sign-in-2"));
    let job = meshy.settle(&job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(redeemer.redeems().len(), 2);
}

/// Once the ten minutes have run out nothing more is redeemed: a sign-in
/// made while the last redeem was under way does not start another.
#[tokio::test(start_paused = true)]
async fn nothing_is_redeemed_after_the_ten_minutes() {
    let redeemer = MockRedeemer::signed_in();
    let meshy = Meshy::scripted(redeemer.clone()).await;
    let slow = MockAnswer::After(
        secs(3),
        Box::new(MockAnswer::Fail(RedeemFailure::AccountMismatch)),
    );
    redeemer.script(
        &ticket(43),
        [MockAnswer::Fail(RedeemFailure::AccountMismatch), slow],
    );
    let job_id = meshy.submit(43, "Hero").await;
    assert_waiting(&meshy.awaiting(&job_id).await, "account_mismatch", "start");
    let began = redeemer.redeems()[0].at;
    tokio::time::sleep_until(began + secs(599)).await;
    redeemer.set_sign_in(signed_in("sign-in-2"));
    tokio::time::sleep_until(began + secs(601)).await;
    assert_eq!(redeemer.redeems().len(), 2, "the sign-in was redeemed");
    redeemer.set_sign_in(signed_in("sign-in-3"));

    let job = meshy.settle(&job_id).await;
    assert_eq!(job["code"], "account_mismatch", "{job}");
    tokio::time::sleep(secs(5)).await;
    assert_eq!(
        redeemer.redeems().len(),
        2,
        "a redeem after the ten minutes"
    );
}

// ── While Meshy prepares the file ───────────────────────────────────────────

/// Meshy refusing the account while it prepares the file waits too. After a
/// new sign-in the redeem starts over, but preparing does not: Meshy has
/// what is left of its ten minutes, which the wait does not count toward.
/// Eight minutes of preparing leave two.
#[tokio::test(start_paused = true)]
async fn an_account_problem_while_preparing_waits_then_prepares_on_what_is_left() {
    for (name, refusal, ready_after) in [
        ("mismatch", vec![mismatch()], None),
        ("401", vec![unauthorized(), unauthorized()], None),
        ("mismatch, then ready", vec![mismatch()], Some(10)),
    ] {
        let meshy = Meshy::start().await;
        meshy.sign_in("a", 1);
        // Eight minutes of preparing, then the refusal. Ten seconds between
        // answers, the longest Meshy may ask for, keeps the round trips few.
        meshy.redeem_answers(std::iter::repeat_n(preparing(10_000), 48));
        meshy.redeem_answers(refusal);
        meshy.token_answers([renewed("access-a2")]);
        let job_id = meshy.submit(9, "Hero").await;
        let job = meshy.awaiting(&job_id).await;
        let issue = if name == "401" {
            "account_reauth_required"
        } else {
            "account_mismatch"
        };
        assert_waiting(&job, issue, name);
        let before = meshy.redeems().len();

        // After the new sign-in Meshy prepares on: the file is ready after
        // `ready_after` more answers, or never.
        meshy.script.redeem.lock().clear();
        match ready_after {
            Some(answers) => {
                meshy.redeem_answers(std::iter::repeat_n(preparing(10_000), answers));
                meshy.redeem_answers([meshy.ready("/hero.glb")]);
            }
            None => meshy.redeem_answers([preparing(10_000)]),
        }
        tokio::time::sleep(secs(60)).await;
        meshy.sign_in("b", 3);
        let job = meshy.settle(&job_id).await;
        let ended = Instant::now();
        let redeems = meshy.redeems();
        assert!(
            redeems[before..].iter().all(|r| r.bearer == "access-b"),
            "{name}"
        );
        assert!(redeems.iter().all(|r| r.ticket == ticket(9)), "{name}");
        if ready_after.is_some() {
            assert_eq!(job["status"], "ok", "{name}: {job}");
            assert_eq!(redeems.len(), before + 11, "{name}");
            continue;
        }
        assert_eq!(job["code"], "download_failed", "{name}: {job}");
        assert_eq!(job["stage"], "preparing", "{name}: {job}");
        assert_eq!(job["details"], json!({"stage": "redeem"}), "{name}: {job}");
        assert_eq!(job["retryable"], true, "{name}: {job}");
        // What was left of the ten minutes after the new sign-in, ten in
        // all. Each round trip to the stand-in moves the test clock on a
        // little, by more on an idle machine, so the first eight minutes
        // are measured, not assumed, and only the sum is exact.
        let before_wait = redeems[before - 1].at - redeems[0].at;
        let after_wait = ended - redeems[before].at;
        assert!(
            after_wait < secs(121),
            "{name}: Meshy prepared {after_wait:?} more after the new sign-in"
        );
        let prepared = before_wait + after_wait;
        assert!(
            prepared > secs(599) && prepared < secs(602),
            "{name}: Meshy prepared for {prepared:?} in all"
        );
    }
}

/// A new sign-in made while the redeem Meshy refuses is under way ends the
/// wait at once, too soon for a client to see it. Preparing still counts
/// across both redeems: ten minutes in all.
#[tokio::test(start_paused = true)]
async fn preparing_counts_across_a_wait_too_short_to_see() {
    let redeemer = MockRedeemer::signed_in();
    let meshy = Meshy::scripted(redeemer.clone()).await;
    let weak = Arc::downgrade(&redeemer);
    let sign_in_meanwhile = MockHook(Arc::new(move || {
        if let Some(redeemer) = weak.upgrade() {
            redeemer.set_sign_in(signed_in("sign-in-2"));
        }
    }));
    // Four minutes of preparing, the wrong account while the right one
    // signs in, then Meshy prepares on.
    redeemer.script(
        &ticket(48),
        std::iter::repeat_n(MockAnswer::Preparing(secs(2)), 120).chain([
            MockAnswer::Hook(
                sign_in_meanwhile,
                Box::new(MockAnswer::Fail(RedeemFailure::AccountMismatch)),
            ),
            MockAnswer::Preparing(secs(2)),
        ]),
    );
    let job_id = meshy.submit(48, "Hero").await;
    let job = meshy.settle(&job_id).await;
    let ended = Instant::now();
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["stage"], "preparing", "{job}");
    assert_eq!(job["details"], json!({"stage": "redeem"}), "{job}");
    let redeems = redeemer.redeems();
    assert!(
        redeems[121].at - redeems[120].at < secs(1),
        "the wait took {:?}",
        redeems[121].at - redeems[120].at
    );
    let prepared = ended - redeems[0].at;
    assert!(
        prepared > secs(599) && prepared < secs(602),
        "Meshy prepared for {prepared:?}"
    );
}

/// Meshy preparing and the job waiting for an account may take turns, but
/// preparing has ten minutes in all: the job ends once they are used up,
/// however often it waited between.
#[tokio::test(start_paused = true)]
async fn preparing_and_waiting_for_an_account_in_turns_end_after_ten_minutes_of_preparing() {
    let redeemer = MockRedeemer::signed_in();
    let meshy = Meshy::scripted(redeemer.clone()).await;
    // Rounds of 130 s preparing, each ending with the wrong account.
    let mut script = Vec::new();
    for _ in 0..6 {
        script.extend(std::iter::repeat_n(MockAnswer::Preparing(secs(2)), 65));
        script.push(MockAnswer::Fail(RedeemFailure::AccountMismatch));
    }
    script.push(MockAnswer::Hang);
    redeemer.script(&ticket(49), script);
    let job_id = meshy.submit(49, "Hero").await;
    let mut waits = 0;
    let job = loop {
        let job = meshy.awaiting(&job_id).await;
        if job["status"] != "running" {
            break job;
        }
        waits += 1;
        assert!(waits <= 6, "{job}");
        tokio::time::sleep(secs(5)).await;
        redeemer.set_sign_in(signed_in(&format!("sign-in-{}", waits + 1)));
        meshy
            .wait_for(&job_id, |job| job["stage"] != "awaiting_account")
            .await;
    };
    let ended = Instant::now();
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["stage"], "preparing", "{job}");
    assert_eq!(job["details"], json!({"stage": "redeem"}), "{job}");
    assert_eq!(waits, 4, "{job}");
    // Ten minutes of preparing, apart from the waits.
    let redeems = redeemer.redeems();
    let waited: Duration = (0..4)
        .map(|round| redeems[66 * round + 66].at - redeems[66 * round + 65].at)
        .sum();
    let prepared = ended - redeems[0].at - waited;
    assert!(
        prepared > secs(599) && prepared < secs(602),
        "Meshy prepared for {prepared:?}"
    );
}

// ── Cancelling ──────────────────────────────────────────────────────────────

/// A job waiting for an account is cancelled at once: it ends `cancelled`
/// in that stage, forgets its ticket, and a later sign-in does not redeem it.
#[tokio::test(start_paused = true)]
async fn cancelling_a_job_that_waits_for_an_account() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);
    meshy.redeem_answers([mismatch()]);
    let job_id = meshy.submit(20, "Hero").await;
    assert_waiting(&meshy.awaiting(&job_id).await, "account_mismatch", "start");

    let (status, job) = meshy.cancel(&job_id, None).await;
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "cancelled", "{job}");
    assert_eq!(job["stage"], "awaiting_account", "{job}");
    assert_eq!(job["retryable"], true, "{job}");
    assert!(job.get("account_issue").is_none(), "{job}");
    assert_eq!(meshy.job(&job_id).await, job, "the job stays as cancelled");
    assert!(!meshy.holds_ticket(&job_id));
    assert!(!meshy.service.is_busy());

    meshy.redeem_answers([meshy.ready("/hero.glb")]);
    meshy.sign_in("b", 2);
    tokio::time::sleep(secs(60)).await;
    assert_eq!(meshy.redeems().len(), 1, "a cancelled job asked Meshy");
    assert!(meshy.fx.adapter_calls().is_empty());
}

/// A target that closed during the wait ends the job when the account
/// comes, without redeeming: Meshy charges the ticket when it hands over
/// the file, and nothing would import it.
#[tokio::test(start_paused = true)]
async fn a_target_that_closed_during_the_wait_is_not_redeemed_for() {
    let meshy = Meshy::start().await;
    meshy.redeem_answers([meshy.ready("/hero.glb")]);
    let job_id = meshy.submit(21, "Hero").await;
    assert_waiting(
        &meshy.awaiting(&job_id).await,
        "account_not_linked",
        "start",
    );

    meshy.close_blender();
    meshy.sign_in("a", 1);
    let job = meshy.settle(&job_id).await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "instance_offline", "{job}");
    assert_eq!(job["stage"], "awaiting_account", "{job}");
    assert!(meshy.redeems().is_empty(), "the ticket was redeemed");
    assert!(meshy.fx.adapter_calls().is_empty());
}

/// Cancelling while Meshy prepares the file stops asking.
#[tokio::test(start_paused = true)]
async fn cancelling_while_meshy_prepares_stops_asking() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);
    meshy.redeem_answers([preparing(2000)]);
    let job_id = meshy.submit(21, "Hero").await;
    meshy
        .wait_for(&job_id, |job| job["stage"] == "preparing")
        .await;
    tokio::time::sleep(secs(5)).await;

    let (status, job) = meshy.cancel(&job_id, Some(&json!({}))).await;
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["code"], "cancelled", "{job}");
    assert_eq!(job["stage"], "preparing", "{job}");
    let asked = meshy.redeems().len();
    tokio::time::sleep(secs(60)).await;
    assert_eq!(meshy.redeems().len(), asked, "Meshy was asked again");
    assert!(!meshy.holds_ticket(&job_id));
    assert!(meshy.fx.staged_dirs().is_empty());
}

/// Cancelling a redeem or a download under way stops it; a download's
/// staged files are removed.
#[tokio::test(start_paused = true)]
async fn cancelling_a_redeem_or_download_under_way() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);

    // A redeem Meshy takes long to answer.
    meshy.redeem_answers([delayed(meshy.ready("/hero.glb"), secs(50))]);
    let job_id = meshy.submit(22, "Hero").await;
    tokio::time::sleep(secs(5)).await;
    assert_eq!(meshy.redeems().len(), 1);
    let (status, job) = meshy.cancel(&job_id, None).await;
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["code"], "cancelled", "{job}");
    assert_eq!(job["stage"], "downloading", "{job}");
    tokio::time::sleep(secs(120)).await;
    assert_eq!(meshy.fx.cdn_requests(), 0, "the redeem's answer was used");
    assert!(meshy.fx.adapter_calls().is_empty());

    // A download that has begun and stalls.
    meshy.script.redeem.lock().clear();
    meshy.redeem_answers([meshy.ready("/slow.glb")]);
    let job_id = meshy.submit(23, "Hero").await;
    let give_up = Instant::now() + secs(60);
    while meshy.fx.staged_dirs().is_empty() {
        assert!(Instant::now() < give_up, "the download never began");
        tokio::time::sleep(millis(50)).await;
    }
    let (status, job) = meshy.cancel(&job_id, None).await;
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["code"], "cancelled", "{job}");
    assert_eq!(job["stage"], "downloading", "{job}");
    tokio::time::sleep(secs(1)).await;
    assert!(
        meshy.fx.staged_dirs().is_empty(),
        "staged files left: {:?}",
        meshy.fx.staged_dirs()
    );
    assert_eq!(meshy.fx.cdn_requests_to("/slow.glb"), 1);
    assert!(meshy.fx.adapter_calls().is_empty());
    assert!(!meshy.holds_ticket(&job_id));
}

/// An import call under way is not cancelled: `409 job_not_cancellable`, and
/// the job ends as it would have. An ended job is returned as it is.
#[tokio::test(start_paused = true)]
async fn an_import_under_way_cannot_be_cancelled() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);
    meshy.redeem_answers([meshy.ready("/hero.glb")]);
    let job_id = meshy.submit(24, "Slow").await;
    meshy
        .wait_for(&job_id, |job| job["stage"] == "importing")
        .await;
    let (status, refusal) = meshy.cancel(&job_id, None).await;
    assert_eq!(status, 409, "{refusal}");
    assert_eq!(refusal["code"], "job_not_cancellable", "{refusal}");
    assert_eq!(refusal["retryable"], false, "{refusal}");

    let job = meshy.settle(&job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(meshy.fx.adapter_calls().len(), 1);
    let (status, again) = meshy.cancel(&job_id, None).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["status"], "ok", "{again}");
    assert_eq!(again["job_id"], job["job_id"]);
    assert!(again.get("code").is_none(), "{again}");
}

/// The cancel route: no body or `{}` only, and a job it knows.
#[tokio::test(start_paused = true)]
async fn the_cancel_route_takes_no_body_and_a_known_job() {
    let meshy = Meshy::start().await;
    let job_id = meshy.submit(25, "Hero").await;
    meshy.awaiting(&job_id).await;

    let (status, error) = meshy
        .cancel(&job_id, Some(&json!({"reason": "bored"})))
        .await;
    assert_eq!(status, 400, "{error}");
    assert_eq!(error["code"], "invalid_payload");
    let (status, error) = meshy.cancel(&job_id, Some(&json!("[]"))).await;
    assert_eq!(status, 400, "{error}");
    assert_eq!(error["code"], "invalid_payload");
    assert_waiting(&meshy.job(&job_id).await, "account_not_linked", "kept");

    let (status, error) = meshy.cancel("job-0000", None).await;
    assert_eq!(status, 404, "{error}");
    assert_eq!(error["code"], "job_not_found");

    let (status, job) = meshy.cancel(&job_id, None).await;
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["code"], "cancelled");
}

// ── Staged files ────────────────────────────────────────────────────────────

/// A ticket job that ends removes its staged files at once.
#[tokio::test(start_paused = true)]
async fn an_ended_ticket_job_removes_its_staged_files() {
    let meshy = Meshy::start().await;
    meshy.sign_in("a", 1);
    meshy.redeem_answers([meshy.ready("/hero.glb")]);
    let job = meshy.settle(&meshy.submit(26, "Broken").await).await;
    assert_eq!(job["code"], "import_failed", "{job}");
    assert_eq!(meshy.fx.adapter_calls().len(), 1);
    assert!(meshy.fx.staged_dirs().is_empty());
}

// ── What the logs keep ──────────────────────────────────────────────────────

/// Waiting for an account, a new sign-in with a token refresh, preparing
/// and cancelling log no ticket, token, sign-in, user or download address.
#[tokio::test(start_paused = true)]
async fn waiting_and_cancelling_log_no_ticket_token_or_address() {
    let meshy = Meshy::start().await;
    let (logs, guard) = super::test_logs::Logs::capture();

    // Waits for an account, then the new sign-in's token is refreshed.
    meshy.sign_in("a", 1);
    meshy.redeem_answers([mismatch(), unauthorized(), meshy.ready("/hero.glb")]);
    meshy.token_answers([renewed("access-b-renewed")]);
    let waited = meshy.submit(50, "Hero").await;
    assert_waiting(&meshy.awaiting(&waited).await, "account_mismatch", "wait");
    meshy.sign_in("b", 2);
    let job = meshy.settle(&waited).await;
    assert_eq!(job["status"], "ok", "{job}");

    // Cancelled while Meshy prepares the file.
    meshy.script.redeem.lock().clear();
    meshy.redeem_answers([preparing(2000)]);
    let prepared = meshy.submit(51, "Hero").await;
    meshy
        .wait_for(&prepared, |job| job["stage"] == "preparing")
        .await;
    assert_eq!(meshy.cancel(&prepared, None).await.0, 200);

    // Cancelled while it waits for an account.
    meshy.script.redeem.lock().clear();
    meshy.redeem_answers([mismatch()]);
    let cancelled = meshy.submit(52, "Hero").await;
    assert_waiting(
        &meshy.awaiting(&cancelled).await,
        "account_mismatch",
        "cancel",
    );
    assert_eq!(meshy.cancel(&cancelled, None).await.0, 200);
    tokio::time::sleep(secs(5)).await;
    drop(guard);

    let logged = logs.text();
    assert!(
        logged.contains("import waits for a Meshy account"),
        "{logged}"
    );
    let cdn = meshy.fx.cdn_url("/hero.glb");
    let cdn_port = cdn.rsplit(':').next().unwrap().split('/').next().unwrap();
    for secret in [
        ticket(50),
        ticket(51),
        ticket(52),
        "access-a".to_string(),
        "access-b".to_string(),
        "refresh-a".to_string(),
        "refresh-b".to_string(),
        "sign-in-a".to_string(),
        "sign-in-b".to_string(),
        "user-a".to_string(),
        "user-b".to_string(),
        "import-tickets".to_string(),
        cdn.clone(),
        format!(":{cdn_port}"),
    ] {
        assert!(!logged.contains(&secret), "{secret}: {logged}");
    }
}
