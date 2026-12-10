//! The redeem in the job: Meshy preparing the file (`preparing`), temporary
//! redeem and download failures tried again, and the time limits of both.
//!
//! Every test runs on the paused test clock: waits of seconds and minutes
//! pass at once, and the time each redeem of [`MockRedeemer`] was asked is
//! exact. The downloads, and the redeems of [`MeshyStub`], go over real
//! loopback sockets, where an answer reaches its reader a moment after it is
//! written. So that the clock does not jump to the next deadline (a request
//! timeout) first, a [`ClockTicker`] moves it on in 1 ms steps, and the
//! times measured over sockets can be a little longer, never shorter.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::time::Instant;

use meshy_dcc_cloud::redeem::{DownloadRefusal, REDEEM_PATH, RedeemFailure};
use meshy_dcc_cloud::{OAUTH_CLIENT_ID, Region, StoredCredentials, TokenStore};

use crate::gateway::account::{AccountConfig, GatewayAccount};

use super::http::import_routes;
use super::service::ImportService;
use super::testing::{
    ContractFixture, MockAnswer, MockRedeem, MockRedeemer, gateway_state, send, ticket,
};
use super::types::AssetSource;

const PREFIX: &str = "/imports";

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn millis(n: u64) -> Duration {
    Duration::from_millis(n)
}

async fn job(app: &Router, job_id: &str) -> Value {
    send(app, Method::GET, &format!("{PREFIX}/jobs/{job_id}"), None)
        .await
        .1
}

/// Submit a Blender import of ticket `t` on `app`; returns the job ID.
async fn submit(app: &Router, t: &str) -> String {
    let (status, accepted) = send(
        app,
        Method::POST,
        &format!("{PREFIX}/import"),
        Some(&json!({"dcc_type": "blender", "ticket": t})),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    accepted["job_id"].as_str().unwrap().to_string()
}

/// Submit the import `body` on `app`; returns the job ID.
async fn submit_body(app: &Router, body: &Value) -> String {
    let (status, accepted) = send(app, Method::POST, &format!("{PREFIX}/import"), Some(body)).await;
    assert_eq!(status, 202, "{accepted}");
    accepted["job_id"].as_str().unwrap().to_string()
}

/// Poll job `job_id` every 100 ms of the test clock until it leaves
/// `running`; returns it with every stage it was seen in, in order.
async fn settle(app: &Router, job_id: &str) -> (Value, Vec<String>) {
    let mut stages: Vec<String> = Vec::new();
    let give_up = Instant::now() + secs(3600);
    loop {
        let job = job(app, job_id).await;
        let stage = job["stage"].as_str().unwrap_or_default().to_string();
        if stages.last() != Some(&stage) {
            stages.push(stage);
        }
        if job["status"] != "running" {
            return (job, stages);
        }
        assert!(Instant::now() < give_up, "job {job_id} did not end: {job}");
        tokio::time::sleep(millis(100)).await;
    }
}

/// The time between consecutive redeems.
fn gaps(redeems: &[MockRedeem]) -> Vec<Duration> {
    redeems.windows(2).map(|w| w[1].at - w[0].at).collect()
}

/// Waits of the test clock are exact up to its millisecond ticks.
fn assert_gaps(actual: &[Duration], expected: &[Duration], name: &str) {
    assert_gaps_within(actual, expected, millis(5), name);
}

/// Every wait is at least the expected one and less than `slack` longer.
fn assert_gaps_within(actual: &[Duration], expected: &[Duration], slack: Duration, name: &str) {
    assert_eq!(actual.len(), expected.len(), "{name}: {actual:?}");
    for (actual, expected) in actual.iter().zip(expected) {
        assert!(
            *actual >= *expected && *actual < *expected + slack,
            "{name}: waited {actual:?}, expected {expected:?}"
        );
    }
}

/// How much longer a wait measured over loopback sockets may come out.
const SOCKET_SLACK: Duration = Duration::from_millis(300);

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

struct Setup {
    fx: ContractFixture,
    redeemer: Arc<MockRedeemer>,
    service: ImportService,
    app: Router,
    _ticker: ClockTicker,
    _dir: tempfile::TempDir,
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let fx = ContractFixture::start(&gs).await;
    let redeemer = MockRedeemer::signed_in();
    let service = fx
        .import_service(&gs)
        .with_ticket_redeemer(redeemer.clone());
    let app = Router::new().nest(PREFIX, import_routes(service.clone(), PREFIX, None));
    Setup {
        fx,
        redeemer,
        service,
        app,
        _ticker: ClockTicker::start(),
        _dir: dir,
    }
}

impl Setup {
    fn redeems_of(&self, t: &str) -> Vec<MockRedeem> {
        self.redeemer
            .redeems()
            .into_iter()
            .filter(|redeem| redeem.ticket == t)
            .collect()
    }
}

/// `preparing` puts the job in its own stage and asks again after the wait
/// Meshy names, with the same ticket and formats, until the file is ready.
/// The job keeps the gateway busy meanwhile.
#[tokio::test(start_paused = true)]
async fn a_file_being_prepared_is_asked_for_again_until_ready() {
    let s = setup().await;
    let t = ticket(1);
    s.redeemer.script(
        &t,
        [
            MockAnswer::Preparing(millis(1500)),
            MockAnswer::Preparing(millis(1500)),
            MockAnswer::Preparing(millis(1500)),
            MockAnswer::Url(s.fx.cdn_url("/hero.glb")),
        ],
    );
    let job_id = submit(&s.app, &t).await;

    tokio::time::sleep(millis(100)).await;
    let preparing = job(&s.app, &job_id).await;
    assert_eq!(preparing["status"], "running", "{preparing}");
    assert_eq!(preparing["stage"], "preparing", "{preparing}");
    assert!(
        s.service.is_busy(),
        "a job being prepared keeps the gateway busy"
    );
    assert!((s.service.activity_probe())());

    let (job, stages) = settle(&s.app, &job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["format"], "glb");
    assert_eq!(stages.first().map(String::as_str), Some("preparing"));

    let redeems = s.redeems_of(&t);
    assert_eq!(redeems.len(), 4, "three times preparing, then ready");
    for redeem in &redeems {
        assert_eq!(redeem.ticket, t);
        assert_eq!(redeem.formats, redeems[0].formats);
    }
    assert_eq!(redeems[0].formats, ["glb", "fbx"]);
    assert_gaps(&gaps(&redeems), &[millis(1500); 3], "preparing");
    assert_eq!(s.fx.cdn_requests(), 1);
    assert!(!s.service.is_busy());
}

/// The stages the website sees: `downloading` until Meshy says it is
/// preparing, `preparing` while it does, and `downloading` again once the
/// file is ready.
#[tokio::test(start_paused = true)]
async fn the_job_goes_back_to_downloading_once_the_file_is_ready() {
    let s = setup().await;
    let t = ticket(2);
    s.redeemer.script(
        &t,
        [
            MockAnswer::After(secs(1), Box::new(MockAnswer::Preparing(secs(2)))),
            MockAnswer::Url(s.fx.cdn_url("/hang.glb")),
        ],
    );
    let job_id = submit(&s.app, &t).await;
    assert_eq!(job(&s.app, &job_id).await["stage"], "downloading");
    tokio::time::sleep(millis(1500)).await;
    assert_eq!(job(&s.app, &job_id).await["stage"], "preparing");
    tokio::time::sleep(secs(2)).await;
    let downloading = job(&s.app, &job_id).await;
    assert_eq!(downloading["stage"], "downloading", "{downloading}");
    assert_eq!(downloading["format"], "glb", "{downloading}");
}

/// Meshy may prepare for ten minutes from its first `preparing`; then the
/// job ends with `download_failed` at the redeem, in the `preparing` stage.
#[tokio::test(start_paused = true)]
async fn preparing_ends_ten_minutes_after_the_first_preparing() {
    let s = setup().await;
    let t = ticket(3);
    s.redeemer.script(
        &t,
        [
            MockAnswer::After(secs(30), Box::new(MockAnswer::Preparing(secs(2)))),
            MockAnswer::Preparing(secs(2)),
        ],
    );
    let job_id = submit(&s.app, &t).await;
    tokio::time::sleep(secs(30 + 599)).await;
    let still = job(&s.app, &job_id).await;
    assert_eq!(still["status"], "running", "{still}");
    assert_eq!(still["stage"], "preparing", "{still}");

    tokio::time::sleep(secs(2)).await;
    let ended = job(&s.app, &job_id).await;
    assert_eq!(ended["status"], "error", "{ended}");
    assert_eq!(ended["code"], "download_failed");
    assert_eq!(ended["details"], json!({"stage": "redeem"}));
    assert_eq!(ended["stage"], "preparing");
    assert_eq!(ended["retryable"], true);
    assert!(
        !ended["message"].as_str().unwrap().contains("mdt_"),
        "{ended}"
    );
    let asked = s.redeems_of(&t).len();
    assert!(asked > 290, "asked every 2 seconds: {asked}");
    assert_eq!(s.fx.cdn_requests(), 0);

    // Nothing is asked once the job ended, and it holds no ticket.
    tokio::time::sleep(secs(60)).await;
    assert_eq!(s.redeems_of(&t).len(), asked);
    let record = s.service.jobs().get(&job_id).unwrap();
    match &record.request.source {
        AssetSource::Ticket(kept) => assert_eq!(kept.take(), None),
        other => panic!("expected a ticket source, got {other:?}"),
    }
}

/// Preparing does not count toward the five minutes of redeeming and
/// downloading: six minutes of it, and the download still succeeds.
#[tokio::test(start_paused = true)]
async fn six_minutes_of_preparing_do_not_use_up_the_five_minutes() {
    let s = setup().await;
    let t = ticket(4);
    let mut script = vec![MockAnswer::After(
        secs(200),
        Box::new(MockAnswer::Preparing(secs(10))),
    )];
    script.extend(std::iter::repeat_n(MockAnswer::Preparing(secs(10)), 35));
    script.push(MockAnswer::Url(s.fx.cdn_url("/hero.glb")));
    s.redeemer.script(&t, script);
    let started = Instant::now();
    let job_id = submit(&s.app, &t).await;
    let (job, stages) = settle(&s.app, &job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert!(stages.contains(&"preparing".to_string()), "{stages:?}");
    assert!(started.elapsed() >= secs(560), "{:?}", started.elapsed());
    assert_eq!(s.redeems_of(&t).len(), 37);
}

/// The five minutes stop while Meshy prepares and run on afterwards: what
/// was left of them when preparing began is left for the download.
#[tokio::test(start_paused = true)]
async fn the_five_minutes_run_on_after_preparing() {
    let s = setup().await;
    let t = ticket(5);
    // 200 s of the five minutes go to the first redeem; preparing takes
    // 60 s; the download that never answers has the 100 s left.
    let mut script = vec![MockAnswer::After(
        secs(200),
        Box::new(MockAnswer::Preparing(secs(10))),
    )];
    script.extend(std::iter::repeat_n(MockAnswer::Preparing(secs(10)), 5));
    script.push(MockAnswer::Url(s.fx.cdn_url("/hang.glb")));
    s.redeemer.script(&t, script);
    let job_id = submit(&s.app, &t).await;

    tokio::time::sleep(secs(359)).await;
    let still = job(&s.app, &job_id).await;
    assert_eq!(still["status"], "running", "{still}");
    assert_eq!(still["stage"], "downloading", "{still}");
    tokio::time::sleep(secs(2)).await;
    let ended = job(&s.app, &job_id).await;
    assert_eq!(ended["code"], "download_failed", "{ended}");
    assert_eq!(ended["details"], json!({"stage": "fetch"}));
    assert_eq!(ended["stage"], "downloading");
}

/// A temporary redeem failure is asked again twice, after 2 and then 5
/// seconds, or after the `Retry-After` Meshy named.
#[tokio::test(start_paused = true)]
async fn temporary_redeem_failures_are_asked_again_twice() {
    let unavailable = || MockAnswer::Fail(RedeemFailure::Unavailable);
    let throttled = |n: u64| {
        MockAnswer::Fail(RedeemFailure::Throttled {
            retry_after: secs(n),
        })
    };
    let cases: Vec<(&str, Vec<MockAnswer>, [Duration; 2])> = vec![
        (
            "unavailable",
            vec![unavailable(), unavailable()],
            [secs(2), secs(5)],
        ),
        (
            "throttled",
            vec![throttled(3), throttled(9)],
            [secs(3), secs(9)],
        ),
        (
            "mixed",
            vec![throttled(1), unavailable()],
            [secs(1), secs(5)],
        ),
    ];
    for (n, (name, failures, waits)) in cases.into_iter().enumerate() {
        let s = setup().await;
        // Tried again twice, then ready.
        let t = ticket(10 + n as u32);
        let mut script = failures.clone();
        script.push(MockAnswer::Url(s.fx.cdn_url("/hero.glb")));
        s.redeemer.script(&t, script);
        let (job, _) = settle(&s.app, &submit(&s.app, &t).await).await;
        assert_eq!(job["status"], "ok", "{name}: {job}");
        let redeems = s.redeems_of(&t);
        assert_eq!(redeems.len(), 3, "{name}");
        assert_gaps(&gaps(&redeems), &waits, name);
        assert!(redeems.iter().all(|r| r.formats == redeems[0].formats));

        // Failing a third time ends the job.
        let t = ticket(20 + n as u32);
        let mut script = failures;
        script.extend([unavailable(), MockAnswer::Url(s.fx.cdn_url("/hero.glb"))]);
        s.redeemer.script(&t, script);
        let (job, stages) = settle(&s.app, &submit(&s.app, &t).await).await;
        assert_eq!(job["status"], "error", "{name}: {job}");
        assert_eq!(job["code"], "download_failed", "{name}");
        assert_eq!(job["details"], json!({"stage": "redeem"}), "{name}");
        assert_eq!(job["stage"], "downloading", "{name}");
        assert_eq!(job["retryable"], true, "{name}");
        assert_eq!(stages, ["downloading"], "{name}");
        assert_eq!(s.redeems_of(&t).len(), 3, "{name}");
        assert_eq!(s.fx.adapter_calls().len(), 1, "{name}");
    }
}

/// A failure that asking again cannot fix ends the job at once: Meshy is
/// asked once.
#[tokio::test(start_paused = true)]
async fn final_redeem_failures_are_asked_once() {
    let s = setup().await;
    for (n, failure) in [
        RedeemFailure::DownloadNotAllowed {
            reason: DownloadRefusal::RateLimited,
            retry_after_ms: Some(45_000),
        },
        RedeemFailure::DownloadNotAllowed {
            reason: DownloadRefusal::QuotaExhausted,
            retry_after_ms: None,
        },
        RedeemFailure::NoCommonFormat {
            available_formats: Some(vec!["usdz".into()]),
        },
        RedeemFailure::TicketExpired,
        RedeemFailure::ReauthRequired,
        RedeemFailure::AccountMismatch,
        RedeemFailure::Internal,
    ]
    .into_iter()
    .enumerate()
    {
        let t = ticket(30 + n as u32);
        s.redeemer.script(
            &t,
            [
                MockAnswer::Fail(failure.clone()),
                MockAnswer::Url(s.fx.cdn_url("/hero.glb")),
            ],
        );
        let (job, _) = settle(&s.app, &submit(&s.app, &t).await).await;
        assert_eq!(job["code"], failure.code(), "{failure:?}: {job}");
        tokio::time::sleep(secs(30)).await;
        assert_eq!(s.redeems_of(&t).len(), 1, "{failure:?}");
    }
    assert_eq!(s.fx.cdn_requests(), 0);
}

/// Asked again while Meshy prepares, a final answer ends the job in the
/// `preparing` stage, and a temporary one is tried again there.
#[tokio::test(start_paused = true)]
async fn answers_while_preparing_end_or_retry_in_that_stage() {
    let s = setup().await;
    let t = ticket(40);
    s.redeemer.script(
        &t,
        [
            MockAnswer::Preparing(secs(2)),
            MockAnswer::Fail(RedeemFailure::Unavailable),
            MockAnswer::Preparing(secs(2)),
            MockAnswer::Fail(RedeemFailure::TicketExpired),
        ],
    );
    let (job, stages) = settle(&s.app, &submit(&s.app, &t).await).await;
    assert_eq!(job["code"], "ticket_expired", "{job}");
    assert_eq!(job["stage"], "preparing", "{job}");
    assert_eq!(
        stages.last().map(String::as_str),
        Some("preparing"),
        "{stages:?}"
    );
    let redeems = s.redeems_of(&t);
    assert_eq!(redeems.len(), 4);
    // Preparing waits 2 s, the failure 2 s (the first retry), preparing 2 s.
    assert_gaps(
        &gaps(&redeems),
        &[secs(2), secs(2), secs(2)],
        "while preparing",
    );
}

/// `preparing` answers use none of the two retries.
#[tokio::test(start_paused = true)]
async fn preparing_uses_none_of_the_retries() {
    let s = setup().await;
    let t = ticket(41);
    s.redeemer.script(
        &t,
        [
            MockAnswer::Fail(RedeemFailure::Unavailable),
            MockAnswer::Preparing(secs(1)),
            MockAnswer::Preparing(secs(1)),
            MockAnswer::Preparing(secs(1)),
            MockAnswer::Fail(RedeemFailure::Unavailable),
            MockAnswer::Url(s.fx.cdn_url("/hero.glb")),
        ],
    );
    let (job, _) = settle(&s.app, &submit(&s.app, &t).await).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(s.redeems_of(&t).len(), 6);
}

/// A download that fails is fetched again from the same address; the
/// retries are the job's, shared with the redeem, and `details.stage` names
/// the step that failed last.
#[tokio::test(start_paused = true)]
async fn failed_downloads_are_fetched_again() {
    let s = setup().await;
    // Fails twice, then downloads.
    let t = ticket(50);
    s.redeemer
        .answer(&t, MockAnswer::Url(s.fx.cdn_url("/flaky.glb")));
    let (job, _) = settle(&s.app, &submit(&s.app, &t).await).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(s.fx.cdn_requests_to("/flaky.glb"), 3);
    assert_eq!(s.redeems_of(&t).len(), 1, "the address is fetched again");

    // Never downloads.
    let t = ticket(51);
    s.redeemer
        .answer(&t, MockAnswer::Url(s.fx.cdn_url("/down.glb")));
    let (job, _) = settle(&s.app, &submit(&s.app, &t).await).await;
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["details"], json!({"stage": "fetch"}));
    assert_eq!(job["retryable"], true);
    assert_eq!(s.fx.cdn_requests_to("/down.glb"), 3);

    // One retry for the redeem, one for the download, then the download
    // fails for good.
    let t = ticket(52);
    s.redeemer.script(
        &t,
        [
            MockAnswer::Fail(RedeemFailure::Unavailable),
            MockAnswer::Url(s.fx.cdn_url("/down.glb")),
        ],
    );
    let (job, _) = settle(&s.app, &submit(&s.app, &t).await).await;
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["details"], json!({"stage": "fetch"}));
    assert_eq!(s.redeems_of(&t).len(), 2);
    assert_eq!(s.fx.cdn_requests_to("/down.glb"), 3 + 2);
}

/// A file the CDN or the download rules refuse is not fetched again. The
/// CDN's refusal may pass with a new ticket, so the job may be retried.
#[tokio::test(start_paused = true)]
async fn refused_files_are_fetched_once() {
    let s = setup().await;
    let t = ticket(59);
    s.redeemer
        .answer(&t, MockAnswer::Url(s.fx.cdn_url("/missing.glb")));
    let (job, _) = settle(&s.app, &submit(&s.app, &t).await).await;
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["details"], json!({"stage": "fetch"}));
    assert_eq!(job["retryable"], true);
    tokio::time::sleep(secs(30)).await;
    assert_eq!(s.fx.cdn_requests_to("/missing.glb"), 1);
    assert_eq!(s.redeems_of(&t).len(), 1);

    for (n, (path, code, fetched)) in [
        ("https://evil.example/model.glb", "invalid_url", 0),
        ("/redirect.glb", "blocked_redirect", 1),
        ("/huge.glb", "file_too_large", 1),
        ("/traversal.zip", "unsafe_archive", 1),
        ("/bomb.zip", "decompression_bomb", 1),
        ("/bundle.zip", "asset_format_mismatch", 1),
    ]
    .into_iter()
    .enumerate()
    {
        let url = if path.starts_with('/') {
            s.fx.cdn_url(path)
        } else {
            path.to_string()
        };
        let t = ticket(60 + n as u32);
        s.redeemer.answer(&t, MockAnswer::Url(url));
        let before = s.fx.cdn_requests();
        let (job, _) = settle(&s.app, &submit(&s.app, &t).await).await;
        assert_eq!(job["code"], code, "{path}: {job}");
        assert_eq!(job["retryable"], false, "{path}");
        tokio::time::sleep(secs(30)).await;
        assert_eq!(s.fx.cdn_requests() - before, fetched, "{path}");
        assert_eq!(s.redeems_of(&t).len(), 1, "{path}");
    }
}

/// The five minutes hold the retries and their waits too.
#[tokio::test(start_paused = true)]
async fn retries_end_with_the_five_minutes() {
    let s = setup().await;
    let t = ticket(70);
    s.redeemer.answer(
        &t,
        MockAnswer::After(
            secs(100),
            Box::new(MockAnswer::Fail(RedeemFailure::Unavailable)),
        ),
    );
    let job_id = submit(&s.app, &t).await;
    tokio::time::sleep(secs(299)).await;
    assert_eq!(job(&s.app, &job_id).await["status"], "running");
    tokio::time::sleep(secs(2)).await;
    let ended = job(&s.app, &job_id).await;
    assert_eq!(ended["code"], "download_failed", "{ended}");
    assert_eq!(ended["details"], json!({"stage": "redeem"}));
    // Asked at 0, 102 and 207 seconds.
    let redeems = s.redeems_of(&t);
    assert_eq!(redeems.len(), 3);
    assert_gaps(&gaps(&redeems), &[secs(102), secs(105)], "five minutes");

    // Out of time while waiting to try again: the failure ends the job.
    let t = ticket(71);
    s.redeemer.answer(
        &t,
        MockAnswer::After(
            secs(299),
            Box::new(MockAnswer::Fail(RedeemFailure::Unavailable)),
        ),
    );
    let started = Instant::now();
    let (ended, _) = settle(&s.app, &submit(&s.app, &t).await).await;
    assert!(started.elapsed() < secs(301), "{:?}", started.elapsed());
    assert_eq!(ended["code"], "download_failed", "{ended}");
    assert_eq!(ended["details"], json!({"stage": "redeem"}));
    assert_eq!(
        ended["message"],
        RedeemFailure::Unavailable.message(),
        "{ended}"
    );
    assert_eq!(s.redeems_of(&t).len(), 1);
}

/// A wait that ends exactly at a time limit ends the job there: nothing
/// is asked or fetched at the limit.
#[tokio::test(start_paused = true)]
async fn nothing_is_asked_once_time_is_up() {
    let s = setup().await;
    // Preparing from the start, every 2 seconds: asked at 0, 2, ..., 598
    // seconds; the wait after the last one ends at the ten minutes.
    let t = ticket(90);
    s.redeemer.answer(&t, MockAnswer::Preparing(secs(2)));
    let (ended, _) = settle(&s.app, &submit(&s.app, &t).await).await;
    assert_eq!(ended["code"], "download_failed", "{ended}");
    assert_eq!(ended["stage"], "preparing", "{ended}");
    assert_eq!(s.redeems_of(&t).len(), 300, "asked at the limit");

    // A temporary failure 2 seconds before the five minutes run out: the
    // retry would come at the limit, so the failure ends the job.
    let t = ticket(91);
    s.redeemer.answer(
        &t,
        MockAnswer::After(
            secs(298),
            Box::new(MockAnswer::Fail(RedeemFailure::Unavailable)),
        ),
    );
    let (ended, _) = settle(&s.app, &submit(&s.app, &t).await).await;
    assert_eq!(ended["code"], "download_failed", "{ended}");
    assert_eq!(
        ended["message"],
        RedeemFailure::Unavailable.message(),
        "{ended}"
    );
    assert_eq!(s.redeems_of(&t).len(), 1, "asked at the limit");
}

/// The download over a real socket: a connection that drops is fetched
/// again, a 429 waits the 1 to 10 seconds of `Retry-After` the CDN names,
/// and a 403 is fetched once.
#[tokio::test(start_paused = true)]
async fn the_cdn_is_fetched_again_after_temporary_failures() {
    let s = setup().await;
    // Dropped twice, then downloaded.
    let t = ticket(92);
    s.redeemer
        .answer(&t, MockAnswer::Url(s.fx.cdn_url("/broken.glb")));
    let (job, _) = settle(&s.app, &submit(&s.app, &t).await).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(s.fx.cdn_requests_to("/broken.glb"), 3);

    // Rate-limited twice for 4 seconds, then downloaded.
    let t = ticket(93);
    s.redeemer
        .answer(&t, MockAnswer::Url(s.fx.cdn_url("/throttled.glb")));
    let started = Instant::now();
    let (job, _) = settle(&s.app, &submit(&s.app, &t).await).await;
    let took = started.elapsed();
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(s.fx.cdn_requests_to("/throttled.glb"), 3);
    assert!(took >= secs(8) && took < secs(9), "waited {took:?}");

    // Refused: fetched once, and the website may try again.
    let t = ticket(94);
    s.redeemer
        .answer(&t, MockAnswer::Url(s.fx.cdn_url("/forbidden.glb")));
    let (job, _) = settle(&s.app, &submit(&s.app, &t).await).await;
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["details"], json!({"stage": "fetch"}));
    assert_eq!(job["retryable"], true);
    tokio::time::sleep(secs(30)).await;
    assert_eq!(s.fx.cdn_requests_to("/forbidden.glb"), 1);
}

/// An import by URL (the management page, `meshy-dcc import --url`) fetches
/// again after the same temporary failures, within its five minutes.
#[tokio::test(start_paused = true)]
async fn imports_by_url_are_fetched_again_too() {
    let s = setup().await;
    let by_url =
        |path: &str| json!({"dcc_type": "blender", "url": s.fx.cdn_url(path), "format": "glb"});
    for (path, status, fetched) in [
        ("/flaky.glb", "ok", 3),
        ("/broken.glb", "ok", 3),
        ("/down.glb", "error", 3),
        ("/missing.glb", "error", 1),
    ] {
        let (job, _) = settle(&s.app, &submit_body(&s.app, &by_url(path)).await).await;
        assert_eq!(job["status"], status, "{path}: {job}");
        if status == "error" {
            assert_eq!(job["code"], "download_failed", "{path}");
            assert_eq!(job["details"], json!({"stage": "fetch"}), "{path}");
        }
        assert_eq!(s.fx.cdn_requests_to(path), fetched, "{path}");
    }

    let started = Instant::now();
    let (job, _) = settle(
        &s.app,
        &submit_body(&s.app, &by_url("/throttled.glb")).await,
    )
    .await;
    let took = started.elapsed();
    assert_eq!(job["status"], "ok", "{job}");
    assert!(took >= secs(8) && took < secs(9), "waited {took:?}");
    assert!(s.redeemer.redeems().is_empty());
}

/// A scripted answer of [`MeshyStub`]: status, headers, body, and how long
/// it takes.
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

fn text_answer(status: u16, body: &str) -> Answer {
    Answer {
        status,
        headers: vec![("content-type", "text/html".into())],
        body: body.to_string(),
        delay: Duration::ZERO,
    }
}

fn with_header(mut answer: Answer, name: &'static str, value: &str) -> Answer {
    answer.headers.push((name, value.to_string()));
    answer
}

fn ready(url: &str) -> Answer {
    json_answer(
        200,
        json!({
            "status": "ready",
            "url": url,
            "format": "glb",
            "animation": false,
            "file_name": "model.glb",
            "url_expires_at": "2026-12-08T12:00:00Z"
        }),
    )
}

fn preparing(retry_after_ms: Option<Value>) -> Answer {
    let mut body = json!({"status": "preparing"});
    if let Some(ms) = retry_after_ms {
        body["retry_after_ms"] = ms;
    }
    json_answer(200, body)
}

fn renewed() -> Answer {
    json_answer(
        200,
        json!({
            "access_token": "access-2",
            "refresh_token": "refresh-2",
            "token_type": "Bearer",
            "expires_in": 3600,
            "user_id": "user-1"
        }),
    )
}

#[derive(Clone, Default)]
struct Script {
    redeem: Arc<Mutex<VecDeque<Answer>>>,
    token: Arc<Mutex<VecDeque<Answer>>>,
    /// Every redeem request: its body and when it came.
    redeems: Arc<Mutex<Vec<(Value, Instant)>>>,
    /// When each token request came.
    tokens: Arc<Mutex<Vec<Instant>>>,
}

async fn respond(answer: Option<Answer>) -> axum::response::Response {
    let answer = answer.unwrap_or_else(|| text_answer(500, "script exhausted"));
    tokio::time::sleep(answer.delay).await;
    let mut response = (StatusCode::from_u16(answer.status).unwrap(), answer.body).into_response();
    for (name, value) in answer.headers {
        response.headers_mut().insert(name, value.parse().unwrap());
    }
    response
}

async fn redeem_route(State(script): State<Script>, body: Bytes) -> axum::response::Response {
    script.redeems.lock().push((
        serde_json::from_slice(&body).unwrap_or(Value::Null),
        Instant::now(),
    ));
    let answer = script.redeem.lock().pop_front();
    respond(answer).await
}

async fn token_route(State(script): State<Script>) -> axum::response::Response {
    script.tokens.lock().push(Instant::now());
    let answer = script.token.lock().pop_front();
    respond(answer).await
}

/// A local stand-in for Meshy's redeem and token endpoints, and an import
/// service that redeems there through the gateway's own account.
struct MeshyStub {
    script: Script,
    fx: ContractFixture,
    app: Router,
    credentials: tempfile::TempDir,
    issuer: String,
    _ticker: ClockTicker,
    /// Holds the port of an issuer nothing serves, so no other test takes it.
    _reserved: Option<tokio::net::TcpSocket>,
    _stop: tokio::sync::oneshot::Sender<()>,
    _dir: tempfile::TempDir,
}

impl MeshyStub {
    async fn start() -> Self {
        let script = Script::default();
        let (port, stop) = super::testing::spawn(
            Router::new()
                .route(REDEEM_PATH, post(redeem_route))
                .route("/openapi/oauth/token", post(token_route))
                .with_state(script.clone()),
        )
        .await;
        Self::serve(script, format!("http://127.0.0.1:{port}"), None, stop).await
    }

    /// Signed in at an issuer whose port is bound but not listening: every
    /// connection is refused.
    async fn unreachable() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let issuer = format!("http://{}", socket.local_addr().unwrap());
        let (stop, _) = tokio::sync::oneshot::channel();
        Self::serve(Script::default(), issuer, Some(socket), stop).await
    }

    async fn serve(
        script: Script,
        issuer: String,
        reserved: Option<tokio::net::TcpSocket>,
        stop: tokio::sync::oneshot::Sender<()>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let credentials = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let fx = ContractFixture::start(&gs).await;
        let account = GatewayAccount::new(AccountConfig {
            token_store_dir: Some(credentials.path().to_path_buf()),
            disable_env_api_key: true,
            ..AccountConfig::default()
        });
        let service = fx
            .import_service(&gs)
            .with_ticket_redeemer(Arc::new(account));
        let app = Router::new().nest(PREFIX, import_routes(service, PREFIX, None));
        let stub = Self {
            script,
            fx,
            app,
            credentials,
            issuer,
            _ticker: ClockTicker::start(),
            _reserved: reserved,
            _stop: stop,
            _dir: dir,
        };
        stub.sign_in(3600);
        stub
    }

    /// Signed in, the access token valid for `expires_in` seconds.
    fn sign_in(&self, expires_in: u64) {
        let now = meshy_dcc_cloud::token_store::now_unix_secs();
        TokenStore::new(self.credentials.path())
            .save(&StoredCredentials {
                region: Region::Global,
                issuer: self.issuer.clone(),
                mcp_resource: format!("{}/mcp", self.issuer),
                client_id: OAUTH_CLIENT_ID.to_string(),
                access_token: "access-1".to_string(),
                refresh_token: Some("refresh-1".to_string()),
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

    fn redeem_answers(&self, answers: impl IntoIterator<Item = Answer>) {
        self.script.redeem.lock().extend(answers);
    }

    fn token_answers(&self, answers: impl IntoIterator<Item = Answer>) {
        self.script.token.lock().extend(answers);
    }

    fn redeems(&self) -> Vec<(Value, Instant)> {
        self.script.redeems.lock().clone()
    }

    fn tokens(&self) -> usize {
        self.script.tokens.lock().len()
    }

    fn token_gaps(&self) -> Vec<Duration> {
        let tokens = self.script.tokens.lock();
        tokens.windows(2).map(|w| w[1] - w[0]).collect()
    }

    fn hero(&self) -> Answer {
        ready(&self.fx.cdn_url("/hero.glb"))
    }

    async fn import(&self, n: u32) -> Value {
        settle(&self.app, &submit(&self.app, &ticket(n)).await)
            .await
            .0
    }
}

/// The waits of `preparing` over HTTP: `retry_after_ms` from 1000 to 10000,
/// otherwise 2000; each time the same request.
#[tokio::test(start_paused = true)]
async fn preparing_waits_as_long_as_meshy_says_within_bounds() {
    let meshy = MeshyStub::start().await;
    meshy.redeem_answers([
        preparing(Some(json!(0))),
        preparing(None),
        preparing(Some(json!(50_000))),
        preparing(Some(json!(1000))),
        preparing(Some(json!(10_000))),
        preparing(Some(json!(1500))),
        meshy.hero(),
    ]);
    let job = meshy.import(80).await;
    assert_eq!(job["status"], "ok", "{job}");
    let redeems = meshy.redeems();
    let gaps: Vec<Duration> = redeems.windows(2).map(|w| w[1].1 - w[0].1).collect();
    assert_gaps_within(
        &gaps,
        &[
            millis(2000),
            millis(2000),
            millis(2000),
            millis(1000),
            millis(10_000),
            millis(1500),
        ],
        SOCKET_SLACK,
        "retry_after_ms",
    );
    for (body, _) in &redeems {
        assert_eq!(
            *body,
            json!({"ticket": ticket(80), "formats": ["glb", "fbx"]})
        );
    }
}

/// Every kind of temporary failure of the redeem, over HTTP: tried again
/// twice, then `download_failed` at the redeem.
#[tokio::test(start_paused = true)]
async fn every_temporary_redeem_failure_is_tried_twice_more() {
    let slow = Answer {
        delay: secs(61),
        ..json_answer(500, json!({}))
    };
    let cases: Vec<(&str, Answer, Duration)> = vec![
        (
            "302",
            with_header(text_answer(302, ""), "location", "https://example.com/"),
            secs(2),
        ),
        ("500", text_answer(500, "<html>"), secs(2)),
        ("502", text_answer(502, "bad gateway"), secs(2)),
        (
            "503",
            json_answer(503, json!({"code": "unavailable"})),
            secs(2),
        ),
        ("504", text_answer(504, ""), secs(2)),
        ("429 without a code", text_answer(429, "slow down"), secs(2)),
        (
            "429 with another code",
            json_answer(429, json!({"code": "rate_limited"})),
            secs(2),
        ),
        (
            "429 Retry-After 4",
            with_header(text_answer(429, ""), "retry-after", "4"),
            secs(4),
        ),
        (
            "429 Retry-After 30",
            with_header(text_answer(429, ""), "retry-after", "30"),
            secs(2),
        ),
        ("200 html", text_answer(200, "<html>"), secs(2)),
        (
            "200 unknown status",
            json_answer(200, json!({"status": "done"})),
            secs(2),
        ),
        (
            "200 ready without the file",
            json_answer(200, json!({"status": "ready"})),
            secs(2),
        ),
        ("no answer within a minute", slow, secs(2)),
    ];
    for (name, answer, first_wait) in cases {
        let meshy = MeshyStub::start().await;
        meshy.redeem_answers([answer.clone(), answer.clone(), meshy.hero()]);
        let job = meshy.import(81).await;
        assert_eq!(job["status"], "ok", "{name}: {job}");
        let redeems = meshy.redeems();
        assert_eq!(redeems.len(), 3, "{name}");
        assert!(
            redeems.iter().all(|(body, _)| *body == redeems[0].0),
            "{name}"
        );
        let started: Vec<Instant> = redeems.iter().map(|(_, at)| *at).collect();
        // A request with no answer ends a minute after the gateway sent it,
        // which the stub saw a moment later: those gaps may come out that
        // moment shorter.
        let (answered, early) = if answer.delay > secs(60) {
            (secs(60), SOCKET_SLACK)
        } else {
            (Duration::ZERO, Duration::ZERO)
        };
        let gaps = vec![
            started[1] - started[0] + early - answered,
            started[2] - started[1] + early - answered,
        ];
        let second_wait = if first_wait == secs(2) {
            secs(5)
        } else {
            first_wait
        };
        assert_gaps_within(
            &gaps,
            &[first_wait, second_wait],
            SOCKET_SLACK + early,
            name,
        );

        meshy.redeem_answers([answer.clone(), answer.clone(), answer, meshy.hero()]);
        let job = meshy.import(82).await;
        assert_eq!(job["status"], "error", "{name}: {job}");
        assert_eq!(job["code"], "download_failed", "{name}");
        assert_eq!(job["details"], json!({"stage": "redeem"}), "{name}");
        assert_eq!(job["retryable"], true, "{name}");
        assert_eq!(meshy.redeems().len(), 6, "{name}");
        assert_eq!(meshy.tokens(), 0, "{name}");
    }
}

/// Temporary failures of the token refresh before a redeem are tried again
/// the same way; the ticket goes out only with a usable token.
#[tokio::test(start_paused = true)]
async fn temporary_refresh_failures_are_tried_twice_more() {
    let cases: Vec<(&str, Answer)> = vec![
        ("503", text_answer(503, "down")),
        ("429", text_answer(429, "busy")),
        (
            "temporarily_unavailable",
            json_answer(400, json!({"error": "temporarily_unavailable"})),
        ),
        ("200 not a token", text_answer(200, "<html>")),
    ];
    for (name, answer) in cases {
        let meshy = MeshyStub::start().await;
        meshy.sign_in(10);
        meshy.token_answers([answer.clone(), answer.clone(), renewed()]);
        meshy.redeem_answers([meshy.hero()]);
        let job = meshy.import(83).await;
        assert_eq!(job["status"], "ok", "{name}: {job}");
        assert_eq!(meshy.tokens(), 3, "{name}");
        assert_eq!(meshy.redeems().len(), 1, "{name}");

        meshy.sign_in(10);
        meshy.token_answers([answer.clone(), answer.clone(), answer, renewed()]);
        let job = meshy.import(84).await;
        assert_eq!(job["code"], "download_failed", "{name}: {job}");
        assert_eq!(job["details"], json!({"stage": "redeem"}), "{name}");
        assert_eq!(meshy.tokens(), 6, "{name}");
        assert_eq!(meshy.redeems().len(), 1, "{name}: the ticket was not sent");
    }
}

/// A Meshy that cannot be reached is tried again too.
#[tokio::test(start_paused = true)]
async fn an_unreachable_meshy_is_tried_twice_more() {
    let meshy = MeshyStub::unreachable().await;
    let started = Instant::now();
    let job = meshy.import(85).await;
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["details"], json!({"stage": "redeem"}));
    assert!(started.elapsed() >= secs(2 + 5), "{:?}", started.elapsed());
}

/// `download_not_allowed`, the community rate limit included, is final
/// whatever the status: Meshy is asked once.
#[tokio::test(start_paused = true)]
async fn download_not_allowed_is_asked_once() {
    for (n, (status, body)) in [
        (403, json!({"code": "download_not_allowed", "reason": "paywall"})),
        (
            429,
            json!({"code": "download_not_allowed", "reason": "rate_limited", "retry_after_ms": 45000}),
        ),
        (
            200,
            json!({"code": "download_not_allowed", "reason": "moderation"}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let meshy = MeshyStub::start().await;
        let refusal = with_header(json_answer(status, body.clone()), "retry-after", "1");
        meshy.redeem_answers([refusal.clone(), refusal, meshy.hero()]);
        let job = meshy.import(86 + n as u32).await;
        assert_eq!(job["code"], "download_not_allowed", "{status}: {job}");
        assert_eq!(job["details"]["reason"], body["reason"], "{status}");
        tokio::time::sleep(secs(30)).await;
        assert_eq!(meshy.redeems().len(), 1, "{status}");
    }
}

/// A rate-limited token refresh waits the 1 to 10 seconds of `Retry-After`
/// Meshy names, as a rate-limited redeem does.
#[tokio::test(start_paused = true)]
async fn a_rate_limited_refresh_waits_as_long_as_meshy_says() {
    let meshy = MeshyStub::start().await;
    meshy.sign_in(10);
    let busy = with_header(text_answer(429, "busy"), "retry-after", "4");
    meshy.token_answers([busy.clone(), busy, renewed()]);
    meshy.redeem_answers([meshy.hero()]);
    let job = meshy.import(95).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(meshy.tokens(), 3);
    assert_gaps_within(
        &meshy.token_gaps(),
        &[secs(4), secs(4)],
        SOCKET_SLACK,
        "refresh Retry-After",
    );
    assert_eq!(meshy.redeems().len(), 1);
}

/// A 401 whose refresh fails for a moment: the job asks again, and the
/// next refresh lets the redeem through.
#[tokio::test(start_paused = true)]
async fn a_401_whose_refresh_fails_for_a_moment_is_asked_again() {
    let meshy = MeshyStub::start().await;
    let expired = with_header(
        json_answer(401, json!({})),
        "www-authenticate",
        "Bearer error=\"invalid_token\"",
    );
    meshy.redeem_answers([expired.clone(), expired, meshy.hero()]);
    meshy.token_answers([text_answer(503, "down"), renewed()]);
    let job = meshy.import(96).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(meshy.redeems().len(), 3);
    assert_eq!(meshy.tokens(), 2);
    assert!(
        meshy
            .redeems()
            .iter()
            .all(|(body, _)| body["ticket"] == ticket(96))
    );
}
