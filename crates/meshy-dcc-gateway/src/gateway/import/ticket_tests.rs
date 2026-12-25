//! Imports by ticket: validation, no account check when one is submitted,
//! idempotency by ticket, the redeem in the job (the formats it sends, the
//! format and animation it answers with) and how its failures end the job.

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

use meshy_dcc_cloud::redeem::{DownloadRefusal, REDEEM_PATH, RedeemFailure};
use meshy_dcc_cloud::{OAUTH_CLIENT_ID, RedeemUrl, Region, SignIn, StoredCredentials, TokenStore};

use crate::gateway::account::{AccountConfig, GatewayAccount};
use crate::gateway::state::GatewayState;

use super::http::import_routes;
use super::service::ImportService;
use super::test_logs::Logs;
use super::testing::{ContractFixture, MockAnswer, MockRedeemer, gateway_state, send, ticket};
use super::types::{AssetSource, ConflictPolicy, ImportTicket, ValidatedImportRequest};

const PREFIX: &str = "/imports";

struct Setup {
    gs: GatewayState,
    fx: ContractFixture,
    redeemer: Arc<MockRedeemer>,
    service: ImportService,
    app: Router,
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
        gs,
        fx,
        redeemer,
        service,
        app,
        _dir: dir,
    }
}

impl Setup {
    async fn import(&self, body: Value) -> (u16, Value) {
        send(
            &self.app,
            Method::POST,
            &format!("{PREFIX}/import"),
            Some(&body),
        )
        .await
    }

    async fn settled(&self, job_id: &str) -> Value {
        settled(&self.app, job_id).await
    }

    /// Submit `body`, which must be accepted, and wait for its job to end.
    async fn import_settled(&self, body: Value) -> Value {
        let (status, accepted) = self.import(body).await;
        assert_eq!(status, 202, "{accepted}");
        self.settled(accepted["job_id"].as_str().unwrap()).await
    }
}

/// Poll job `job_id` on `app` until it leaves `running`.
async fn settled(app: &Router, job_id: &str) -> Value {
    for _ in 0..500 {
        let (_, job) = send(app, Method::GET, &format!("{PREFIX}/jobs/{job_id}"), None).await;
        if job["status"] != "running" {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("job {job_id} did not settle");
}

fn blender(ticket: &str) -> Value {
    json!({"dcc_type": "blender", "ticket": ticket, "format": "glb"})
}

/// The formats the Blender fixture declares, in its order.
fn blender_formats() -> Vec<String> {
    vec!["glb".to_string(), "fbx".to_string()]
}

#[tokio::test]
async fn a_ticket_is_redeemed_in_the_job_then_downloaded_and_imported() {
    let s = setup().await;
    let t = ticket(1);
    s.redeemer
        .answer(&t, MockAnswer::Url(s.fx.cdn_url("/hero.glb")));

    let (status, accepted) = s.import(blender(&t)).await;
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["stage"], "downloading");
    let job_id = accepted["job_id"].as_str().unwrap();
    let job = s.settled(job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["format"], "glb", "{job}");
    assert_eq!(s.redeemer.redeemed(), std::slice::from_ref(&t));
    // The redeem asks for the target connector's formats, in its order.
    assert_eq!(s.redeemer.formats_sent(), vec![blender_formats()]);
    assert_eq!(s.fx.adapter_calls().len(), 1);

    // Neither the ticket nor the redeemed URL shows anywhere.
    let shown = job.to_string();
    assert!(
        !shown.contains("mdt_") && !shown.contains("hero.glb?"),
        "{shown}"
    );
    // The ended job no longer holds the ticket.
    let record = s.service.jobs().get(job_id).unwrap();
    match &record.request.source {
        AssetSource::Ticket(kept) => assert_eq!(kept.take(), None),
        other => panic!("expected a ticket source, got {other:?}"),
    }
}

#[tokio::test]
async fn ticket_and_url_rules() {
    let s = setup().await;
    let bad = "mdt_not-a-ticket-SECRET";
    for (body, code) in [
        (json!({"dcc_type": "blender"}), "missing_source"),
        (
            json!({"dcc_type": "blender", "ticket": null}),
            "missing_source",
        ),
        (
            json!({"dcc_type": "blender", "format": "glb"}),
            "missing_source",
        ),
        (
            json!({"dcc_type": "blender", "format": "glb", "ticket": null}),
            "missing_source",
        ),
        (
            json!({"dcc_type": "blender", "format": "glb", "ticket": bad}),
            "invalid_ticket",
        ),
        (
            json!({"dcc_type": "blender", "format": "glb", "ticket": ""}),
            "invalid_ticket",
        ),
        (
            json!({"dcc_type": "blender", "format": "glb", "ticket": 47}),
            "invalid_ticket",
        ),
        (
            json!({"dcc_type": "blender", "format": "glb", "ticket": format!("{} ", ticket(1))}),
            "invalid_ticket",
        ),
        (
            json!({"dcc_type": "blender", "format": "glb", "ticket": ticket(1), "url": s.fx.cdn_url("/hero.glb")}),
            "invalid_payload",
        ),
        // Without a ticket, the URL names the format.
        (
            json!({"dcc_type": "blender", "url": s.fx.cdn_url("/hero.glb")}),
            "invalid_format",
        ),
        (
            json!({"dcc_type": "blender", "format": "zip", "url": s.fx.cdn_url("/hero.glb")}),
            "invalid_format",
        ),
    ] {
        let (status, error) = s.import(body.clone()).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(error["code"], code, "{body}");
        assert_eq!(error["retryable"], false);
        assert!(!error.to_string().contains("SECRET"), "{error}");
        assert!(!error.to_string().contains("mdt_"), "{error}");
    }
    assert!(s.redeemer.redeemed().is_empty());

    // Where URLs are not accepted, `url` is a forbidden field.
    let tickets_only = Router::new().nest(
        PREFIX,
        import_routes(s.service.clone().accepting_urls(false), PREFIX, None),
    );
    for body in [
        json!({"dcc_type": "blender", "format": "glb", "url": s.fx.cdn_url("/hero.glb")}),
        json!({"dcc_type": "blender", "format": "glb", "url": null}),
        json!({"dcc_type": "blender", "format": "glb", "ticket": ticket(1), "url": s.fx.cdn_url("/hero.glb")}),
    ] {
        let (status, error) = send(
            &tickets_only,
            Method::POST,
            &format!("{PREFIX}/import"),
            Some(&body),
        )
        .await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(error["code"], "forbidden_field", "{body}");
    }
    // There a missing source is a missing ticket.
    let (status, error) = send(
        &tickets_only,
        Method::POST,
        &format!("{PREFIX}/import"),
        Some(&json!({"dcc_type": "blender", "format": "glb"})),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(error["code"], "missing_ticket");
}

/// Submitting a ticket does not check the account: the instance is picked
/// as for any import, and the job waits for an account when it redeems.
#[tokio::test]
async fn submitting_a_ticket_does_not_check_the_account() {
    let s = setup().await;
    for (sign_in, issue) in [
        (SignIn::SignedOut, "account_not_linked"),
        (SignIn::ReauthRequired, "account_reauth_required"),
    ] {
        s.redeemer.set_sign_in(sign_in);
        s.redeemer
            .answer(&ticket(2), MockAnswer::Fail(RedeemFailure::ReauthRequired));
        // Two live Houdini instances, and nothing installed for `maxwell`.
        let (status, error) = s
            .import(json!({"dcc_type": "houdini", "ticket": ticket(2)}))
            .await;
        assert_eq!(status, 409, "{error}");
        assert_eq!(error["code"], "ambiguous_instance");
        let (status, error) = s
            .import(json!({"dcc_type": "maxwell", "ticket": ticket(2)}))
            .await;
        assert_eq!(status, 404, "{error}");
        assert_eq!(error["code"], "adapter_not_installed");

        let (status, accepted) = s.import(blender(&ticket(2))).await;
        assert_eq!(status, 202, "{accepted}");
        let job_id = accepted["job_id"].as_str().unwrap();
        let mut job = Value::Null;
        for _ in 0..200 {
            job = send(
                &s.app,
                Method::GET,
                &format!("{PREFIX}/jobs/{job_id}"),
                None,
            )
            .await
            .1;
            if job["stage"] == "awaiting_account" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(job["status"], "running", "{job}");
        assert_eq!(job["account_issue"], issue, "{job}");
        assert_eq!(
            s.service.cancel(job_id).unwrap().code.as_deref(),
            Some("cancelled")
        );
    }
    // Neither without credentials nor with a sign-in to renew was Meshy
    // asked.
    assert!(s.redeemer.redeemed().is_empty());

    // A URL import needs no account.
    let (status, accepted) = s
        .import(json!({"dcc_type": "blender", "url": s.fx.cdn_url("/hero.glb"), "format": "glb"}))
        .await;
    assert_eq!(status, 202, "{accepted}");

    // A service that cannot redeem tickets takes the import, and its job
    // ends.
    let bare = s.fx.import_service(&gateway_state(s._dir.path()));
    let app = Router::new().nest(PREFIX, import_routes(bare, PREFIX, None));
    let (status, accepted) = send(
        &app,
        Method::POST,
        &format!("{PREFIX}/import"),
        Some(&blender(&ticket(3))),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job = settled(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["code"], "internal_error", "{job}");
}

#[tokio::test]
async fn idempotency_compares_the_ticket_before_the_account() {
    let s = setup().await;
    s.redeemer.answer(&ticket(4), MockAnswer::Hang);
    let first =
        json!({"request_id": "r-1", "dcc_type": "blender", "ticket": ticket(4), "format": "glb"});
    let (status, accepted) = s.import(first.clone()).await;
    assert_eq!(status, 202, "{accepted}");

    // The same request again finds its job, even once the account is gone.
    s.redeemer.set_sign_in(SignIn::SignedOut);
    let (status, again) = s.import(first.clone()).await;
    assert_eq!(status, 202, "{again}");
    assert_eq!(again["job_id"], accepted["job_id"]);

    // Another ticket under the same request ID is another request.
    let mut other = first;
    other["ticket"] = json!(ticket(5));
    let (status, error) = s.import(other).await;
    assert_eq!(status, 409, "{error}");
    assert_eq!(error["code"], "request_id_conflict");
}

/// How each redeem failure ends the job: the code, whether the website may
/// retry, `details.stage` for `download_failed`, and fixed wording. (The
/// temporary failure is tried twice more first, on the paused clock.)
#[tokio::test(start_paused = true)]
async fn every_redeem_failure_ends_the_job_with_its_code() {
    let s = setup().await;
    // Account failures wait for a sign-in instead (`account_wait_tests`).
    for (n, failure) in [
        RedeemFailure::TicketExpired,
        RedeemFailure::Unavailable,
        RedeemFailure::Internal,
        RedeemFailure::NoCommonFormat {
            available_formats: None,
        },
        RedeemFailure::DownloadNotAllowed {
            reason: DownloadRefusal::Moderation,
            retry_after_ms: None,
        },
    ]
    .into_iter()
    .enumerate()
    {
        let t = ticket(10 + n as u32);
        s.redeemer.answer(&t, MockAnswer::Fail(failure.clone()));
        let (status, accepted) = s.import(blender(&t)).await;
        assert_eq!(status, 202, "{accepted}");
        let job = s.settled(accepted["job_id"].as_str().unwrap()).await;
        assert_eq!(job["status"], "error", "{job}");
        assert_eq!(job["stage"], "downloading");
        assert_eq!(job["code"], failure.code(), "{failure:?}");
        assert_eq!(job["retryable"], failure.retryable(), "{failure:?}");
        assert_eq!(job["message"], failure.message());
        assert!(job.get("format").is_none(), "{job}");
        match failure {
            RedeemFailure::Unavailable => {
                assert_eq!(job["details"], json!({"stage": "redeem"}));
            }
            RedeemFailure::DownloadNotAllowed { .. } => {
                assert_eq!(job["details"], json!({"reason": "moderation"}));
            }
            _ => assert!(job.get("details").is_none(), "{job}"),
        }
    }
    assert!(s.fx.adapter_calls().is_empty(), "nothing was imported");
}

/// A ticket's format is chosen when it is redeemed: the request needs none,
/// and one it sends is not used.
#[tokio::test]
async fn a_tickets_format_is_neither_required_nor_used() {
    let s = setup().await;
    for (n, format) in [None, Some("zip"), Some("obj"), Some("g.lb"), Some("glb")]
        .into_iter()
        .enumerate()
    {
        let t = ticket(50 + n as u32);
        s.redeemer.answer(
            &t,
            MockAnswer::Asset {
                url: s.fx.cdn_url("/bundle.zip"),
                format: "fbx".into(),
                animation: false,
            },
        );
        let mut body = json!({"dcc_type": "blender", "ticket": t});
        if let Some(format) = format {
            body["format"] = json!(format);
        }
        let job = s.import_settled(body).await;
        assert_eq!(job["status"], "ok", "{format:?}: {job}");
        assert_eq!(job["format"], "fbx", "{format:?}");
    }
    assert_eq!(s.redeemer.formats_sent(), vec![blender_formats(); 5]);
}

/// The job downloads, stages and imports the format Meshy chose, and
/// reports it.
#[tokio::test]
async fn the_job_downloads_and_imports_the_redeemed_format() {
    let s = setup().await;
    let t = ticket(60);
    s.redeemer.answer(
        &t,
        MockAnswer::Asset {
            url: s.fx.cdn_url("/bundle.zip"),
            format: "fbx".into(),
            animation: false,
        },
    );
    let job = s.import_settled(blender(&t)).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["format"], "fbx");
    assert_eq!(s.fx.cdn_requests(), 1);
    let calls = s.fx.adapter_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let variant = &calls[0]["arguments"]["descriptor"]["variants"][0];
    assert_eq!(variant["format"], "fbx", "{variant}");
    assert!(
        variant["local_path"]
            .as_str()
            .unwrap()
            .ends_with("model.fbx"),
        "{variant}"
    );
}

/// Meshy answering with a format that was not asked for is a fault: nothing
/// is downloaded.
#[tokio::test]
async fn a_redeemed_format_that_was_not_asked_for_is_an_internal_error() {
    let s = setup().await;
    let t = ticket(61);
    s.redeemer.answer(
        &t,
        MockAnswer::Asset {
            url: s.fx.cdn_url("/hero.glb"),
            format: "usdz".into(),
            animation: false,
        },
    );
    let job = s.import_settled(blender(&t)).await;
    assert_eq!(job["code"], "internal_error", "{job}");
    assert_eq!(job["stage"], "downloading");
    assert_eq!(job["retryable"], false);
    assert!(job.get("format").is_none(), "{job}");
    assert_eq!(s.fx.cdn_requests(), 0, "nothing was downloaded");
    assert!(s.fx.adapter_calls().is_empty());
}

/// `no_common_format` carries the formats the connector imports (those the
/// redeem sent) and the formats Meshy has.
#[tokio::test]
async fn no_common_format_reports_both_format_lists() {
    let s = setup().await;
    for (n, available) in [Some(vec!["usdz".to_string()]), None]
        .into_iter()
        .enumerate()
    {
        let t = ticket(62 + n as u32);
        s.redeemer.answer(
            &t,
            MockAnswer::Fail(RedeemFailure::NoCommonFormat {
                available_formats: available.clone(),
            }),
        );
        let job = s.import_settled(blender(&t)).await;
        assert_eq!(job["status"], "error", "{job}");
        assert_eq!(job["code"], "no_common_format");
        assert_eq!(job["stage"], "downloading");
        assert_eq!(job["retryable"], false);
        assert_eq!(job["supported_formats"], json!(["glb", "fbx"]));
        match available {
            Some(formats) => assert_eq!(job["available_formats"], json!(formats)),
            None => assert!(job.get("available_formats").is_none(), "{job}"),
        }
        assert!(job.get("details").is_none(), "{job}");
    }
    assert_eq!(s.fx.cdn_requests(), 0, "nothing was downloaded");
    assert!(s.fx.adapter_calls().is_empty());
}

/// `download_not_allowed` ends the job at once, with the reason and the
/// rate limit's wait in `details`.
#[tokio::test]
async fn download_not_allowed_ends_the_job_with_its_reason() {
    use DownloadRefusal::*;
    let s = setup().await;
    let cases = [
        (QuotaExhausted, None, json!({"reason": "quota_exhausted"})),
        (Paywall, None, json!({"reason": "paywall"})),
        (Moderation, None, json!({"reason": "moderation"})),
        (NotFound, None, json!({"reason": "not_found"})),
        (
            RateLimited,
            Some(1500),
            json!({"reason": "rate_limited", "retry_after_ms": 1500}),
        ),
        (RateLimited, None, json!({"reason": "rate_limited"})),
        (Other, None, json!({"reason": "other"})),
    ];
    for (n, (reason, retry_after_ms, details)) in cases.into_iter().enumerate() {
        let t = ticket(70 + n as u32);
        s.redeemer.answer(
            &t,
            MockAnswer::Fail(RedeemFailure::DownloadNotAllowed {
                reason,
                retry_after_ms,
            }),
        );
        let job = s.import_settled(blender(&t)).await;
        assert_eq!(job["code"], "download_not_allowed", "{job}");
        assert_eq!(job["stage"], "downloading");
        assert_eq!(job["retryable"], false);
        assert_eq!(job["details"], details, "{reason:?}");
    }
    assert_eq!(s.redeemer.redeemed().len(), 7, "each redeemed once");
    assert!(s.fx.adapter_calls().is_empty());
}

/// Animation is checked against what the ticket redeems for, before the
/// download; the request's `animation` is not used for a ticket.
#[tokio::test]
async fn animation_is_checked_against_the_redeemed_file() {
    let s = setup().await;
    // Painter does not import animation.
    let t = ticket(80);
    s.redeemer.answer(
        &t,
        MockAnswer::Asset {
            url: s.fx.cdn_url("/hero.glb"),
            format: "glb".into(),
            animation: true,
        },
    );
    let job = s
        .import_settled(json!({"dcc_type": "substance3d-painter", "ticket": t, "animation": false}))
        .await;
    assert_eq!(job["code"], "animation_not_supported", "{job}");
    assert_eq!(job["stage"], "downloading");
    assert_eq!(job["retryable"], true);
    assert_eq!(s.fx.cdn_requests(), 0, "nothing was downloaded");
    assert!(s.fx.adapter_calls().is_empty());

    // Blender does: the import call says whether the file has animation.
    for (n, animated) in [true, false].into_iter().enumerate() {
        let t = ticket(81 + n as u32);
        s.redeemer.answer(
            &t,
            MockAnswer::Asset {
                url: s.fx.cdn_url("/hero.glb"),
                format: "glb".into(),
                animation: animated,
            },
        );
        let job = s
            .import_settled(json!({"dcc_type": "blender", "ticket": t, "animation": !animated}))
            .await;
        assert_eq!(job["status"], "ok", "{job}");
        let calls = s.fx.adapter_calls();
        let call = calls.last().unwrap();
        assert_eq!(call["arguments"]["extra"]["animation"], animated, "{call}");
    }
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_string()).collect()
}

/// The import call says what Meshy said of the file and nothing it did not:
/// no list of animations is not an empty one.
#[tokio::test]
async fn the_import_call_says_what_the_file_holds() {
    let s = setup().await;
    let url = s.fx.cdn_url("/hero.glb");
    let skinned = |animations: &[&str]| MockAnswer::Skinned {
        url: url.clone(),
        format: "glb".into(),
        animations: names(animations),
    };
    for (n, dcc, answer, extra) in [
        (
            1,
            "blender",
            MockAnswer::Url(url.clone()),
            json!({"animation": false}),
        ),
        (
            2,
            "blender",
            skinned(&[]),
            json!({"animation": false, "skeletal": true, "animation_names": []}),
        ),
        (
            3,
            "blender",
            skinned(&["Walking", "我的动作"]),
            json!({"animation": true, "skeletal": true, "animation_names": ["Walking", "我的动作"]}),
        ),
        // A connector without animation learns only that there is a skeleton.
        (
            4,
            "substance3d-painter",
            skinned(&[]),
            json!({"skeletal": true, "conflict_policy": "import_resource"}),
        ),
    ] {
        s.redeemer.answer(&ticket(n), answer);
        let job = s
            .import_settled(json!({
                "dcc_type": dcc, "ticket": ticket(n), "conflict_policy": "import_resource"
            }))
            .await;
        assert_eq!(job["status"], "ok", "{job}");
        let calls = s.fx.adapter_calls();
        assert_eq!(calls.last().unwrap()["arguments"]["extra"], extra);
    }
}

/// A job that waited for a decision still says what its file holds.
#[tokio::test]
async fn a_resolved_import_still_says_what_the_file_holds() {
    let s = setup().await;
    s.redeemer.answer(
        &ticket(1),
        MockAnswer::Skinned {
            url: s.fx.cdn_url("/hero.glb"),
            format: "glb".into(),
            animations: vec![],
        },
    );
    let job = s
        .import_settled(json!({"dcc_type": "substance3d-painter", "ticket": ticket(1)}))
        .await;
    assert_eq!(job["status"], "needs_action", "{job}");
    let job_id = job["job_id"].as_str().unwrap();
    let (status, resumed) = send(
        &s.app,
        Method::POST,
        &format!("{PREFIX}/jobs/{job_id}/resolve"),
        Some(&json!({"conflict_policy": "import_resource"})),
    )
    .await;
    assert_eq!(status, 202, "{resumed}");
    let job = s.settled(job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    let calls = s.fx.adapter_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["arguments"]["extra"]["skeletal"], true);
}

/// A connector that would lose animations refuses a file with several before
/// the download, and names the command that updates it.
#[tokio::test]
async fn several_animations_need_a_connector_that_takes_them() {
    let s = setup().await;
    let mut n = 0;
    for (dcc, declared, format, animations, taken) in [
        ("maya", None, "fbx", 2, false),
        ("3dsmax", None, "fbx", 2, false),
        ("c4d", None, "glb", 2, false),
        ("Cinema4D", None, "fbx", 2, false),
        ("touchdesigner", None, "fbx", 2, false),
        ("touchdesigner", None, "glb", 2, true),
        ("unreal", None, "fbx", 2, true),
        ("blender", None, "fbx", 2, true),
        ("unity", None, "fbx", 2, true),
        ("godot", None, "glb", 2, true),
        // What the connector says comes first.
        ("maya", Some(true), "fbx", 2, true),
        ("touchdesigner", Some(true), "fbx", 2, true),
        ("unreal", Some(false), "glb", 2, false),
        // One animation, or none, is no question.
        ("maya", None, "fbx", 1, true),
        ("maya", Some(false), "fbx", 1, true),
        ("3dsmax", None, "fbx", 0, true),
    ] {
        n += 1;
        let case = format!("{dcc} {declared:?} {format} {animations}");
        let id = format!("44440000-0000-4000-8000-{n:012}");
        s.fx.register_host(&s.gs, dcc, &id, declared);
        let path = if format == "fbx" {
            "/bundle.zip"
        } else {
            "/hero.glb"
        };
        s.redeemer.answer(
            &ticket(n),
            MockAnswer::Skinned {
                url: s.fx.cdn_url(path),
                format: format.into(),
                animations: names(&["Walking", "Running"][..animations]),
            },
        );
        let (downloads, calls) = (s.fx.cdn_requests(), s.fx.adapter_calls().len());
        let job = s
            .import_settled(json!({"dcc_type": dcc, "instance_id": id, "ticket": ticket(n)}))
            .await;
        if taken {
            assert_eq!(job["status"], "ok", "{case}: {job}");
            continue;
        }
        assert_eq!(
            job["code"], "multiple_animations_not_supported",
            "{case}: {job}"
        );
        assert_eq!(job["stage"], "downloading", "{case}");
        assert_eq!(job["retryable"], false, "{case}");
        let command = format!("meshy-dcc install --dcc-type {} ", dcc.to_lowercase());
        assert!(
            job["command"].as_str().unwrap().starts_with(&command),
            "{case}: {job}"
        );
        assert_eq!(
            s.fx.cdn_requests(),
            downloads,
            "{case}: nothing was downloaded"
        );
        assert_eq!(
            s.fx.adapter_calls().len(),
            calls,
            "{case}: nothing was imported"
        );
    }
}

/// Without a list of names nothing is known to be lost: the import goes on.
#[tokio::test]
async fn unnamed_animations_are_not_refused() {
    let s = setup().await;
    let id = "44440000-0000-4000-8000-000000000001";
    s.fx.register_host(&s.gs, "maya", id, None);
    s.redeemer.answer(
        &ticket(1),
        MockAnswer::Asset {
            url: s.fx.cdn_url("/bundle.zip"),
            format: "fbx".into(),
            animation: true,
        },
    );
    let job = s
        .import_settled(json!({"dcc_type": "maya", "ticket": ticket(1)}))
        .await;
    assert_eq!(job["status"], "ok", "{job}");
}

/// Animation names go to the connector and come back in the read-back. No
/// log line and no `Debug` output has them, whether the import succeeds, is
/// incomplete, fails or is refused.
#[tokio::test]
async fn animation_names_reach_no_log_and_no_debug_output() {
    let s = setup().await;
    s.fx.register_host(&s.gs, "maya", "44440000-0000-4000-8000-000000000001", None);
    let (logs, guard) = Logs::capture();
    let mut shown = String::new();
    for (n, dcc, name, status) in [
        (1, "blender", "Hero", "ok"),
        (2, "blender", "Partial", "ok"),
        (3, "blender", "Broken", "error"),
        (4, "maya", "Hero", "error"),
    ] {
        s.redeemer.answer(
            &ticket(n),
            MockAnswer::Skinned {
                url: s.fx.cdn_url("/hero.glb"),
                format: "glb".into(),
                animations: names(&["Zorbing dance", "机密动作"]),
            },
        );
        let job = s
            .import_settled(json!({"dcc_type": dcc, "ticket": ticket(n), "name": name}))
            .await;
        assert_eq!(job["status"], status, "{job}");
        if status == "ok" {
            assert_eq!(job["readback"]["imported_animations"][0], "Zorbing dance");
        } else {
            assert!(!job.to_string().contains("Zorbing"), "{job}");
        }
        let record = s
            .service
            .jobs()
            .get(job["job_id"].as_str().unwrap())
            .unwrap();
        // A refused job keeps nothing of the file.
        let kept = record.contents.animation_names.is_some();
        assert_eq!(kept, dcc == "blender", "{record:?}");
        shown.push_str(&format!("{record:?}{:?}", record.to_response()));
    }
    drop(guard);
    shown.push_str(&logs.text());
    assert!(shown.contains("[2 names]"), "{shown}");
    for secret in ["Zorbing", "机密"] {
        assert!(!shown.contains(secret), "{shown}");
    }
}

#[tokio::test]
async fn the_redeemed_url_is_checked_and_fetched_like_any_other() {
    let s = setup().await;
    // Off the CDN allowlist.
    s.redeemer.answer(
        &ticket(20),
        MockAnswer::Url("https://evil.example/model.glb".to_string()),
    );
    // The CDN answers 404.
    s.redeemer
        .answer(&ticket(21), MockAnswer::Url(s.fx.cdn_url("/missing.glb")));

    let (_, accepted) = s.import(blender(&ticket(20))).await;
    let job = s.settled(accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["code"], "invalid_url", "{job}");

    let (_, accepted) = s.import(blender(&ticket(21))).await;
    let job = s.settled(accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["retryable"], true);
    assert_eq!(job["details"], json!({"stage": "fetch"}));
}

/// The redeem and the download share one five-minute limit.
#[tokio::test(start_paused = true)]
async fn a_redeem_that_never_answers_ends_after_five_minutes() {
    let s = setup().await;
    s.redeemer.answer(&ticket(30), MockAnswer::Hang);
    let (status, accepted) = s.import(blender(&ticket(30))).await;
    assert_eq!(status, 202, "{accepted}");
    let job_id = accepted["job_id"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_secs(299)).await;
    let (_, job) = send(
        &s.app,
        Method::GET,
        &format!("{PREFIX}/jobs/{job_id}"),
        None,
    )
    .await;
    assert_eq!(job["status"], "running", "{job}");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (_, job) = send(
        &s.app,
        Method::GET,
        &format!("{PREFIX}/jobs/{job_id}"),
        None,
    )
    .await;
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["details"], json!({"stage": "redeem"}));
    assert_eq!(job["retryable"], true);
}

#[test]
fn requests_and_tickets_never_show_the_ticket_or_url() {
    let t = ticket(40);
    let request = ValidatedImportRequest {
        request_id: "r".into(),
        dcc_type: "blender".into(),
        instance_id: None,
        source: AssetSource::Ticket(ImportTicket::new(t.clone())),
        name: None,
        animation: None,
        conflict_policy: ConflictPolicy::Ask,
        auto_launch_confirmed: false,
        interactive: true,
    };
    let shown = format!("{request:?}");
    assert!(!shown.contains(&t), "{shown}");
    assert!(shown.contains("sha256:"), "{shown}");
    let record = super::jobs::JobRecord::running(&request, "downloading");
    assert!(!format!("{record:?}").contains(&t));

    let url = AssetSource::Url {
        url: "https://assets.meshy.ai/a.glb?Signature=s3cr3t".into(),
        format: "glb".into(),
    };
    let shown = format!("{url:?}");
    assert!(
        !shown.contains("s3cr3t") && shown.contains("glb"),
        "{shown}"
    );

    // Equal by SHA-256; taken once for every clone.
    let ticket = ImportTicket::new(t.clone());
    let clone = ticket.clone();
    assert_eq!(ticket, ImportTicket::new(t.clone()));
    assert_ne!(ticket, ImportTicket::new(super::testing::ticket(41)));
    assert_eq!(clone.take(), Some(t));
    assert_eq!(ticket.take(), None);
    assert_eq!(ticket.short_hash().len(), 8);
}

/// A scripted answer: the status, the `Retry-After` seconds and the body.
type Answer = (u16, Option<u64>, Value);

/// A local stand-in for Meshy's redeem endpoint: scripted answers, and every
/// request body it received.
#[derive(Clone, Default)]
struct RedeemEndpoint {
    answers: Arc<Mutex<VecDeque<Answer>>>,
    bodies: Arc<Mutex<Vec<Value>>>,
}

async fn redeem_route(
    State(endpoint): State<RedeemEndpoint>,
    body: Bytes,
) -> axum::response::Response {
    endpoint
        .bodies
        .lock()
        .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
    let (status, retry_after, body) =
        endpoint
            .answers
            .lock()
            .pop_front()
            .unwrap_or((500, None, json!({})));
    let mut response = (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response();
    if let Some(secs) = retry_after {
        response
            .headers_mut()
            .insert("retry-after", secs.to_string().parse().unwrap());
    }
    response
}

impl RedeemEndpoint {
    /// Serve at a new loopback port; returns its base URL and the handle that
    /// keeps it up.
    async fn start(answers: Vec<Answer>) -> (Self, String, StopOnDrop) {
        let endpoint = Self::default();
        endpoint.answers.lock().extend(answers);
        let app = Router::new()
            .route(REDEEM_PATH, post(redeem_route))
            .with_state(endpoint.clone());
        let (port, stop) = super::testing::spawn(app).await;
        (
            endpoint,
            format!("http://127.0.0.1:{port}"),
            StopOnDrop(Some(stop)),
        )
    }

    fn formats_sent(&self) -> Vec<Value> {
        self.bodies
            .lock()
            .iter()
            .map(|body| body["formats"].clone())
            .collect()
    }
}

struct StopOnDrop(Option<tokio::sync::oneshot::Sender<()>>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(stop) = self.0.take() {
            let _ = stop.send(());
        }
    }
}

fn ready(url: &str, format: &str) -> Value {
    json!({
        "status": "ready",
        "url": url,
        "format": format,
        "animation": false,
        "file_name": format!("model.{format}"),
        "url_expires_at": "2026-12-08T12:00:00Z"
    })
}

/// The gateway account, signed in at `issuer`, redeeming at `redeem_url`
/// when set.
fn signed_in_account(
    dir: &std::path::Path,
    issuer: &str,
    redeem_url: Option<RedeemUrl>,
) -> GatewayAccount {
    let now = meshy_dcc_cloud::token_store::now_unix_secs();
    TokenStore::new(dir)
        .save(&StoredCredentials {
            region: Region::Global,
            issuer: issuer.to_string(),
            mcp_resource: format!("{issuer}/mcp"),
            client_id: OAUTH_CLIENT_ID.to_string(),
            access_token: "access-1".to_string(),
            refresh_token: Some("refresh-1".to_string()),
            token_type: "Bearer".to_string(),
            scope: None,
            expires_at: now + 3600,
            generation: 1,
            updated_at: now,
            user_id: Some("user-1".to_string()),
            token_endpoint: None,
            sign_in_id: None,
            refresh_failed_at: None,
        })
        .unwrap();
    GatewayAccount::new(AccountConfig {
        token_store_dir: Some(dir.to_path_buf()),
        disable_env_api_key: true,
        redeem_url,
        ..AccountConfig::default()
    })
}

/// A redeem sent again within one job sends the same body, even when the
/// instance declares other formats meanwhile. Here the gateway's own account
/// sends it again after a rate limit; the job store keeping a job's formats
/// for its later redeems is tested in `jobs.rs`.
#[tokio::test]
async fn every_redeem_of_a_job_sends_the_formats_of_its_first() {
    let dir = tempfile::tempdir().unwrap();
    let credentials = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let fx = ContractFixture::start(&gs).await;
    let (meshy, issuer, _server) = RedeemEndpoint::start(vec![
        (429, Some(1), json!({"code": "rate_limited"})),
        (200, None, ready(&fx.cdn_url("/hero.glb"), "glb")),
    ])
    .await;
    let account = signed_in_account(credentials.path(), &issuer, None);
    let service = fx
        .import_service(&gs)
        .with_ticket_redeemer(Arc::new(account));
    let app = Router::new().nest(PREFIX, import_routes(service, PREFIX, None));

    let (status, accepted) = send(
        &app,
        Method::POST,
        &format!("{PREFIX}/import"),
        Some(&json!({"dcc_type": "blender", "ticket": ticket(90)})),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    while meshy.bodies.lock().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The connector declares other formats while the redeem waits.
    let mut entry = gs.registry.list_instances("blender").remove(0);
    entry.extras.get_mut("capabilities").unwrap()["scene_import"]["formats"] = json!(["obj"]);
    gs.registry.register(entry).unwrap();

    let job = settled(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["format"], "glb");
    assert_eq!(
        meshy.formats_sent(),
        vec![json!(["glb", "fbx"]), json!(["glb", "fbx"])]
    );
    let bodies = meshy.bodies.lock().clone();
    assert_eq!(bodies[0]["ticket"], ticket(90));
    assert_eq!(bodies[0], bodies[1]);
}

/// With a redeem address configured, the gateway's account redeems there,
/// with the credentials of its issuer.
#[tokio::test]
async fn the_gateway_account_redeems_at_the_configured_address() {
    let dir = tempfile::tempdir().unwrap();
    let credentials = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let fx = ContractFixture::start(&gs).await;
    let (issuer_endpoint, issuer, _issuer_server) = RedeemEndpoint::start(Vec::new()).await;
    let (redeem_host, redeem_base, _redeem_server) =
        RedeemEndpoint::start(vec![(200, None, ready(&fx.cdn_url("/bundle.zip"), "fbx"))]).await;
    let redeem_url = RedeemUrl::parse(&format!("{redeem_base}{REDEEM_PATH}"));
    let account = signed_in_account(credentials.path(), &issuer, redeem_url);
    let service = fx
        .import_service(&gs)
        .with_ticket_redeemer(Arc::new(account));
    let app = Router::new().nest(PREFIX, import_routes(service, PREFIX, None));

    let (status, accepted) = send(
        &app,
        Method::POST,
        &format!("{PREFIX}/import"),
        Some(&json!({"dcc_type": "blender", "ticket": ticket(91)})),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job = settled(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["format"], "fbx");
    assert!(issuer_endpoint.bodies.lock().is_empty());
    assert_eq!(redeem_host.formats_sent(), vec![json!(["glb", "fbx"])]);
}
