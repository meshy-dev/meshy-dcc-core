//! Imports by ticket: validation, the account check and its place in the
//! order of checks, idempotency by ticket, the redeem in the job and how its
//! failures end the job.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::Method;
use serde_json::{Value, json};

use meshy_dcc_cloud::LocalAccount;
use meshy_dcc_cloud::redeem::RedeemFailure;

use super::http::import_routes;
use super::service::ImportService;
use super::testing::{ContractFixture, MockAnswer, MockRedeemer, gateway_state, send, ticket};
use super::types::{AssetSource, ConflictPolicy, ImportTicket, ValidatedImportRequest};

const PREFIX: &str = "/imports";

struct Setup {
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
        for _ in 0..500 {
            let (_, job) = send(
                &self.app,
                Method::GET,
                &format!("{PREFIX}/jobs/{job_id}"),
                None,
            )
            .await;
            if job["status"] != "running" {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("job {job_id} did not settle");
    }
}

fn blender(ticket: &str) -> Value {
    json!({"dcc_type": "blender", "ticket": ticket, "format": "glb"})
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
    assert_eq!(s.redeemer.redeemed(), std::slice::from_ref(&t));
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
        (
            json!({"dcc_type": "blender", "format": "zip", "ticket": ticket(1)}),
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

/// The account is checked after the idempotency lookup and before an
/// instance is picked, from local credentials only.
#[tokio::test]
async fn a_ticket_needs_a_connected_account_before_an_instance_is_picked() {
    let s = setup().await;
    // Two live Houdini instances: picking one would be `ambiguous_instance`,
    // and nothing is installed for `maxwell`.
    for dcc in ["houdini", "maxwell", "blender"] {
        for (account, code) in [
            (LocalAccount::SignedOut, "account_not_linked"),
            (
                LocalAccount::ReauthRequired {
                    region: meshy_dcc_cloud::Region::Cn,
                },
                "account_reauth_required",
            ),
        ] {
            s.redeemer.set_account(account);
            let (status, error) = s
                .import(json!({"dcc_type": dcc, "ticket": ticket(2), "format": "glb"}))
                .await;
            assert_eq!(status, 409, "{dcc} {error}");
            assert_eq!(error["code"], code, "{dcc}");
            assert_eq!(error["retryable"], false);
        }
    }
    assert!(s.redeemer.redeemed().is_empty());

    // A URL import needs no account.
    let (status, accepted) = s
        .import(json!({"dcc_type": "blender", "url": s.fx.cdn_url("/hero.glb"), "format": "glb"}))
        .await;
    assert_eq!(status, 202, "{accepted}");

    // No redeemer at all: no account.
    let bare = s.fx.import_service(&gateway_state(s._dir.path()));
    let app = Router::new().nest(PREFIX, import_routes(bare, PREFIX, None));
    let (status, error) = send(
        &app,
        Method::POST,
        &format!("{PREFIX}/import"),
        Some(&blender(&ticket(3))),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(error["code"], "account_not_linked");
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
    s.redeemer.set_account(LocalAccount::SignedOut);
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
/// retry, `details.stage` for `download_failed`, and fixed wording.
#[tokio::test]
async fn every_redeem_failure_ends_the_job_with_its_code() {
    let s = setup().await;
    for (n, failure) in [
        RedeemFailure::ReauthRequired,
        RedeemFailure::AccountMismatch,
        RedeemFailure::TicketExpired,
        RedeemFailure::Unavailable,
        RedeemFailure::Internal,
    ]
    .into_iter()
    .enumerate()
    {
        let t = ticket(10 + n as u32);
        s.redeemer.answer(&t, MockAnswer::Fail(failure));
        let (status, accepted) = s.import(blender(&t)).await;
        assert_eq!(status, 202, "{accepted}");
        let job = s.settled(accepted["job_id"].as_str().unwrap()).await;
        assert_eq!(job["status"], "error", "{job}");
        assert_eq!(job["stage"], "downloading");
        assert_eq!(job["code"], failure.code(), "{failure:?}");
        assert_eq!(job["retryable"], failure.retryable(), "{failure:?}");
        assert_eq!(job["message"], failure.message());
        if failure == RedeemFailure::Unavailable {
            assert_eq!(job["details"], json!({"stage": "redeem"}));
        } else {
            assert!(job.get("details").is_none(), "{job}");
        }
    }
    assert!(s.fx.adapter_calls().is_empty(), "nothing was imported");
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
        format: "glb".into(),
        name: None,
        animation: None,
        conflict_policy: ConflictPolicy::Ask,
        auto_launch_confirmed: false,
    };
    let shown = format!("{request:?}");
    assert!(!shown.contains(&t), "{shown}");
    assert!(shown.contains("sha256:"), "{shown}");
    let record = super::jobs::JobRecord::running(&request, "downloading");
    assert!(!format!("{record:?}").contains(&t));

    let url = AssetSource::Url("https://assets.meshy.ai/a.glb?Signature=s3cr3t".into());
    assert!(!format!("{url:?}").contains("s3cr3t"));

    // Equal by SHA-256; taken once for every clone.
    let ticket = ImportTicket::new(t.clone());
    let clone = ticket.clone();
    assert_eq!(ticket, ImportTicket::new(t.clone()));
    assert_ne!(ticket, ImportTicket::new(super::testing::ticket(41)));
    assert_eq!(clone.take(), Some(t));
    assert_eq!(ticket.take(), None);
    assert_eq!(ticket.short_hash().len(), 8);
}
