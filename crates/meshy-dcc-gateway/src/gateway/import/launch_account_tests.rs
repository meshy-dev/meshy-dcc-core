//! Starting the host of a ticket import only once this computer has a Meshy
//! sign-in to redeem the ticket with.
//!
//! A ticket job that has to start its host first looks at the local sign-in.
//! With none, or one that has to be made again, the job waits in the
//! `awaiting_account` stage and the host is not started; a new sign-in
//! starts it. What cannot be told locally does not hold the import up.

use axum::http::StatusCode;

use meshy_dcc_cloud::redeem::{RedeemFailure, RedeemFuture, SignInCheck, TicketRedeemer};
use meshy_dcc_cloud::token_store::SignIn;

use crate::gateway::account::{AccountConfig, GatewayAccount};

use super::super::testing::MockRedeem;
use super::*;

fn glb() -> Option<Value> {
    Some(declaration("blender", &["glb"], false, false))
}

/// [`launch_setup`], redeeming with `redeemer`.
async fn launch_with(redeemer: Arc<dyn TicketRedeemer>) -> Launch {
    let mut l = launch_setup(glb(), true).await;
    l.service = ImportService::new(l.host.clone(), fetcher(&l._cdn, l._dirs.1.path()))
        .with_ticket_redeemer(redeemer);
    l.app = routes(&l.service);
    l
}

/// Redeeming with a [`MockRedeemer`] whose local sign-in is `sign_in`, and
/// which hands over a model for `ticket(1)` and `ticket(2)`.
async fn launch_signed(sign_in: SignIn) -> (Launch, Arc<MockRedeemer>) {
    let redeemer = MockRedeemer::signed_in();
    redeemer.set_sign_in(sign_in);
    let l = launch_with(redeemer.clone()).await;
    for n in [1, 2] {
        redeemer.answer(&ticket(n), MockAnswer::Url(l._cdn.url("/hero.glb")));
    }
    (l, redeemer)
}

fn signed_in(id: &str) -> SignIn {
    SignIn::SignedIn { id: id.to_string() }
}

impl Launch {
    /// Send `ticket(n)` to Blender, confirming its start; returns the job ID.
    async fn send_ticket(&self, n: u32) -> String {
        let (status, accepted) = post_import(
            &self.app,
            json!({"dcc_type": "blender", "ticket": ticket(n), "auto_launch_confirmed": true}),
        )
        .await;
        assert_eq!(status, 202, "{accepted}");
        assert_eq!(accepted["stage"], "launching_host");
        accepted["job_id"].as_str().unwrap().to_string()
    }

    /// Poll job `job_id` until it is in `stage` or has ended.
    async fn in_stage(&self, job_id: &str, stage: &str) -> Value {
        for _ in 0..400 {
            let job = get_job(&self.app, job_id).await.1;
            if job["stage"] == stage || job["status"] != "running" {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job {job_id} did not reach {stage}");
    }

    fn starts(&self) -> usize {
        self.host.launches.load(Ordering::SeqCst)
    }

    /// The user opens a Blender of their own.
    fn open_blender(&self) -> String {
        register(&self.host.gs, "blender", self.other.port, glb(), OLD)
    }

    /// Make `instance_id` one that is still starting: a connector registers
    /// without a port until it can take calls. Returns it as it was, ready.
    fn still_starting(&self, instance_id: &str) -> ServiceEntry {
        let registry = &self.host.gs.registry;
        let ready = registry
            .list_all()
            .into_iter()
            .find(|entry| entry.instance_id.to_string() == instance_id)
            .unwrap();
        let mut booting = ready.clone();
        booting.status = ServiceStatus::Booting;
        booting.port = 0;
        booting.metadata.remove("mcp_url");
        registry.register(booting).unwrap();
        ready
    }
}

/// Without a sign-in, or with one that has to be made again, the job waits
/// for an account and the host stays closed. A new sign-in starts the host
/// within two seconds, and the import goes on as usual.
#[tokio::test]
async fn the_host_starts_only_after_an_account_is_connected() {
    for (before, issue) in [
        (SignIn::SignedOut, "account_not_linked"),
        (SignIn::ReauthRequired, "account_reauth_required"),
    ] {
        let (l, redeemer) = launch_signed(before).await;
        let job_id = l.send_ticket(1).await;
        let job = l.in_stage(&job_id, "awaiting_account").await;
        assert_eq!(job["status"], "running", "{job}");
        assert_eq!(job["stage"], "awaiting_account", "{job}");
        assert_eq!(job["account_issue"], issue, "{job}");
        assert!(job.get("instance_id").is_none(), "{job}");
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(l.starts(), 0, "the host was started without an account");
        assert!(l.service.is_busy(), "a waiting job keeps the gateway busy");

        redeemer.set_sign_in(signed_in("new"));
        let connected = Instant::now();
        let job = l.in_stage(&job_id, "launching_host").await;
        assert_eq!(job["stage"], "launching_host", "{job}");
        assert!(job.get("account_issue").is_none(), "{job}");
        while l.starts() == 0 {
            assert!(connected.elapsed() < Duration::from_secs(2), "not started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let job = settle(&l.app, &job_id).await;
        assert_eq!(job["status"], "ok", "{job}");
        assert_eq!(job["instance_id"], l.fresh_id.as_str());
        assert_eq!(l.starts(), 1);
        assert_eq!(redeemer.redeemed(), vec![ticket(1)]);
        assert_eq!(l.fresh.import_calls().len(), 1);
    }
}

/// With a usable sign-in, or a credential file that cannot be read, the
/// host starts at once; an import of a URL needs no account.
#[tokio::test]
async fn an_import_with_nothing_to_wait_for_starts_its_host_at_once() {
    for sign_in in [signed_in("a"), SignIn::Unreadable] {
        let (l, _redeemer) = launch_signed(sign_in).await;
        let job_id = l.send_ticket(1).await;
        let sent = Instant::now();
        while l.starts() == 0 {
            assert!(sent.elapsed() < Duration::from_millis(400), "not started");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let job = settle(&l.app, &job_id).await;
        assert_eq!(job["status"], "ok", "{job}");
    }
    let (l, _redeemer) = launch_signed(SignIn::SignedOut).await;
    let job = l.send("glb").await;
    assert_eq!(job["status"], "ok", "{job}");
}

/// A job cancelled while it waits ends there and drops its ticket. An
/// account connected afterwards starts nothing.
#[tokio::test]
async fn cancelling_the_wait_never_starts_the_host() {
    let (l, redeemer) = launch_signed(SignIn::SignedOut).await;
    let job_id = l.send_ticket(1).await;
    l.in_stage(&job_id, "awaiting_account").await;
    let job = l.service.cancel(&job_id).unwrap();
    assert_eq!(job.code.as_deref(), Some("cancelled"));
    assert_eq!(job.stage, "awaiting_account");
    assert!(!holds_ticket(&l.service, &job_id));

    redeemer.set_sign_in(signed_in("late"));
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(l.starts(), 0, "a cancelled job started the host");
    assert!(redeemer.redeems().is_empty());
}

/// Nobody connects an account for ten minutes: the job ends with the issue
/// it waited on, and the host was never started.
#[tokio::test(start_paused = true)]
async fn a_wait_that_runs_out_never_starts_the_host() {
    let (l, redeemer) = launch_signed(SignIn::SignedOut).await;
    let sent = tokio::time::Instant::now();
    let job_id = l.send_ticket(1).await;
    tokio::time::sleep(Duration::from_secs(598)).await;
    let job = get_job(&l.app, &job_id).await.1;
    assert_eq!(job["stage"], "awaiting_account", "{job}");
    let job = settle(&l.app, &job_id).await;
    assert!(sent.elapsed() <= Duration::from_secs(601));
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "account_not_linked", "{job}");
    assert_eq!(job["stage"], "awaiting_account", "{job}");
    assert_eq!(job["retryable"], false, "{job}");
    redeemer.set_sign_in(signed_in("late"));
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(l.starts(), 0);
}

/// The ten minutes are the job's: a wait after the redeem has what the wait
/// before the start left. Starting the host does not count.
#[tokio::test(start_paused = true)]
async fn the_waits_before_the_start_and_after_the_redeem_share_ten_minutes() {
    let (l, redeemer) = launch_signed(SignIn::SignedOut).await;
    *l.host.register_after.lock() = Duration::from_secs(60);
    redeemer.answer(&ticket(1), MockAnswer::Fail(RedeemFailure::AccountMismatch));
    let job_id = l.send_ticket(1).await;
    tokio::time::sleep(Duration::from_secs(400)).await;
    redeemer.set_sign_in(signed_in("other"));
    tokio::time::sleep(Duration::from_secs(30)).await;
    let job = get_job(&l.app, &job_id).await.1;
    assert_eq!(job["stage"], "launching_host", "{job}");
    tokio::time::sleep(Duration::from_secs(35)).await;
    let job = get_job(&l.app, &job_id).await.1;
    assert_eq!(job["stage"], "awaiting_account", "{job}");
    assert_eq!(job["account_issue"], "account_mismatch", "{job}");
    let MockRedeem { at: asked, .. } = redeemer.redeems()[0].clone();
    let job = loop {
        let job = get_job(&l.app, &job_id).await.1;
        if job["status"] != "running" {
            break job;
        }
        assert!(asked.elapsed() < Duration::from_secs(300), "{job}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    assert_eq!(job["code"], "account_mismatch", "{job}");
    let waited = asked.elapsed();
    assert!(
        waited >= Duration::from_secs(197) && waited <= Duration::from_secs(202),
        "{waited:?} left of the ten minutes"
    );
}

/// The user opened the application themselves while the job waited: the
/// import goes there and nothing is started. With several open the job does
/// not pick one.
#[tokio::test]
async fn an_application_opened_during_the_wait_is_not_started_again() {
    let (l, redeemer) = launch_signed(SignIn::SignedOut).await;
    let job_id = l.send_ticket(1).await;
    l.in_stage(&job_id, "awaiting_account").await;
    let opened = l.open_blender();
    redeemer.set_sign_in(signed_in("new"));
    let job = settle(&l.app, &job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["instance_id"], opened.as_str());
    assert_eq!(l.starts(), 0, "a second Blender was started");
    assert_eq!(l.other.import_calls().len(), 1);

    let (l, redeemer) = launch_signed(SignIn::SignedOut).await;
    let job_id = l.send_ticket(1).await;
    l.in_stage(&job_id, "awaiting_account").await;
    l.open_blender();
    register(&l.host.gs, "blender", l.fresh.port, glb(), OLD);
    redeemer.set_sign_in(signed_in("new"));
    let job = settle(&l.app, &job_id).await;
    assert_eq!(job["code"], "ambiguous_instance", "{job}");
    assert_eq!(job["stage"], "launching_host", "{job}");
    assert_eq!(job["retryable"], true, "{job}");
    assert_eq!(l.starts(), 0);
    assert!(redeemer.redeems().is_empty());
}

/// The application the user opened is still starting when the account is
/// connected: the job waits for that one instead of starting another.
#[tokio::test]
async fn an_application_still_starting_after_the_wait_is_waited_for() {
    let (l, redeemer) = launch_signed(SignIn::SignedOut).await;
    let job_id = l.send_ticket(1).await;
    l.in_stage(&job_id, "awaiting_account").await;
    let opened = l.open_blender();
    let ready = l.still_starting(&opened);
    redeemer.set_sign_in(signed_in("new"));
    l.in_stage(&job_id, "launching_host").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(l.starts(), 0, "a second Blender was started");
    assert!(redeemer.redeems().is_empty());

    l.host.gs.registry.register(ready).unwrap();
    let job = settle(&l.app, &job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["instance_id"], opened.as_str());
    assert_eq!(l.starts(), 0);
}

/// Of two applications still starting, one gets ready while the job looks:
/// the import goes to the one that is ready.
#[tokio::test]
async fn an_application_that_gets_ready_during_the_look_is_the_target() {
    let (l, redeemer) = launch_signed(SignIn::SignedOut).await;
    let job_id = l.send_ticket(1).await;
    l.in_stage(&job_id, "awaiting_account").await;
    let slow = register(&l.host.gs, "blender", l.fresh.port, glb(), OLD);
    let quick = l.open_blender();
    l.still_starting(&slow);
    *l.host.ready_next.lock() = Some(l.still_starting(&quick));
    redeemer.set_sign_in(signed_in("new"));
    let job = settle(&l.app, &job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["instance_id"], quick.as_str());
    assert_eq!(l.starts(), 0);
    assert!(l.fresh.import_calls().is_empty());
}

/// Two models waiting for the same account start the host once: the second
/// joins the start under way, or finds the host the first one started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jobs_that_waited_together_start_the_host_once() {
    for apart in [50, 350] {
        let (l, redeemer) = launch_signed(SignIn::SignedOut).await;
        // A start reports its instance once it is registered.
        *l.host.register_after.lock() = Duration::ZERO;
        let first = l.send_ticket(1).await;
        tokio::time::sleep(Duration::from_millis(apart)).await;
        let second = l.send_ticket(2).await;
        for job_id in [&first, &second] {
            l.in_stage(job_id, "awaiting_account").await;
        }
        redeemer.set_sign_in(signed_in("new"));
        for job_id in [&first, &second] {
            let job = settle(&l.app, job_id).await;
            assert_eq!(job["status"], "ok", "{apart} ms apart: {job}");
            assert_eq!(job["instance_id"], l.fresh_id.as_str());
        }
        assert_eq!(l.starts(), 1, "{apart} ms apart");
    }
}

/// A [`MockRedeemer`] whose check of the sign-in never ends.
struct StuckCheck(Arc<MockRedeemer>);

impl TicketRedeemer for StuckCheck {
    fn sign_in(&self) -> SignIn {
        self.0.sign_in()
    }
    fn check_sign_in(&self) -> SignInCheck<'_> {
        Box::pin(std::future::pending())
    }
    fn redeem<'a>(&'a self, ticket: &'a str, formats: &'a [String]) -> RedeemFuture<'a> {
        self.0.redeem(ticket, formats)
    }
}

/// A check that takes too long (the network hangs) is given up after three
/// seconds: the host starts and the redeem finds out.
#[tokio::test(start_paused = true)]
async fn a_check_that_hangs_does_not_hold_the_start_up() {
    let redeemer = MockRedeemer::signed_in();
    let l = launch_with(Arc::new(StuckCheck(redeemer))).await;
    let sent = tokio::time::Instant::now();
    l.send_ticket(1).await;
    while l.starts() == 0 {
        assert!(sent.elapsed() <= Duration::from_millis(3_100), "held up");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A token endpoint that answers every refresh with `status` and `body`,
/// and an account whose access token is due and has a refresh token.
async fn due_account(
    status: StatusCode,
    body: Value,
) -> (
    Arc<GatewayAccount>,
    Arc<AtomicUsize>,
    tempfile::TempDir,
    tokio::sync::oneshot::Sender<()>,
) {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let (port, stop) = spawn(Router::new().route(
        "/openapi/oauth/token",
        post(move || {
            count.fetch_add(1, Ordering::SeqCst);
            let body = body.clone();
            async move { (status, axum::Json(body)) }
        }),
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let now = meshy_dcc_cloud::token_store::now_unix_secs();
    let issuer = format!("http://127.0.0.1:{port}");
    std::fs::write(
        dir.path().join("auth.json"),
        json!({
            "region": "global",
            "issuer": issuer,
            "mcp_resource": format!("{issuer}/mcp"),
            "client_id": meshy_dcc_cloud::OAUTH_CLIENT_ID,
            "access_token": "access-old",
            "refresh_token": "refresh-old",
            "token_type": "Bearer",
            "expires_at": now - 60,
            "generation": 1,
            "updated_at": now - 3600,
            "sign_in_id": "sign-in-old",
        })
        .to_string(),
    )
    .unwrap();
    let account = Arc::new(GatewayAccount::new(AccountConfig {
        token_store_dir: Some(dir.path().to_path_buf()),
        disable_env_api_key: true,
        ..AccountConfig::default()
    }));
    (account, asked, dir, stop)
}

/// A sign-in whose access token is due is renewed before the host starts.
/// When Meshy refuses the renewal the job waits for a new sign-in; when the
/// renewal fails for another reason nothing is known, and the host starts.
#[tokio::test]
async fn a_sign_in_that_expired_is_found_before_the_host_starts() {
    let (account, asked, _dir, _stop) =
        due_account(StatusCode::BAD_REQUEST, json!({"error": "invalid_grant"})).await;
    let l = launch_with(account).await;
    let job_id = l.send_ticket(1).await;
    let job = l.in_stage(&job_id, "awaiting_account").await;
    assert_eq!(job["account_issue"], "account_reauth_required", "{job}");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(l.starts(), 0, "the host was started without an account");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    l.service.cancel(&job_id).unwrap();

    let (account, asked, _dir, _stop) =
        due_account(StatusCode::SERVICE_UNAVAILABLE, json!({})).await;
    let l = launch_with(account).await;
    let job_id = l.send_ticket(1).await;
    let sent = Instant::now();
    while l.starts() == 0 {
        assert!(sent.elapsed() < Duration::from_secs(3), "held up");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    l.service.cancel(&job_id).unwrap();
}
