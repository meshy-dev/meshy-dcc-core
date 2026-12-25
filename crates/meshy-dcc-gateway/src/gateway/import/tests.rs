//! Import service tests: the management API's import routes, their access
//! rules, activity reporting, and resuming a job without a second download.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::routing::{get, post};
use serde_json::{Value, json};

use meshy_dcc_transport::discovery::types::ServiceEntry;

use super::AssetFetcher;
use super::host::GatewayImportHost;
use super::service::{ImportService, ResolveOutcome};
use super::testing::{gateway_state, spawn};

async fn settle(service: &ImportService, job_id: &str) -> Value {
    for _ in 0..250 {
        let job = serde_json::to_value(service.job(job_id).unwrap()).unwrap();
        if job["status"] != "running" {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("job {job_id} did not settle");
}

#[cfg(feature = "admin")]
mod admin_surface {
    use std::net::SocketAddr;

    use axum::body::{Body, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt;

    use super::*;
    use crate::gateway::admin::state::AdminState;
    use crate::gateway::import::testing::{
        ContractFixture, IMPORT_CONTRACT_GOLDEN, assert_golden, run_shared_cases,
    };
    use crate::gateway::router::build_gateway_router_with_admin;

    #[tokio::test]
    async fn admin_import_routes_match_the_golden_contract() {
        let dir = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let fx = ContractFixture::start(&gs).await;
        let admin = AdminState::new(gs.clone()).with_imports(fx.import_service(&gs));
        let app = build_gateway_router_with_admin(gs, Some(admin), "/admin");
        let records = run_shared_cases(&app, "/admin/api/imports", &fx).await;
        assert_golden(IMPORT_CONTRACT_GOLDEN, &records);
    }

    #[tokio::test]
    async fn admin_import_routes_serve_only_the_management_page_on_this_computer() {
        let dir = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let app = build_gateway_router_with_admin(gs.clone(), Some(AdminState::new(gs)), "/admin");
        // Requests that reach a handler stop at validation or the unknown job.
        let routes = [
            ("GET", "/admin/api/imports/targets", None),
            ("POST", "/admin/api/imports/import", Some("{}")),
            ("GET", "/admin/api/imports/jobs/job-1", None),
            (
                "POST",
                "/admin/api/imports/jobs/job-1/resolve",
                Some(r#"{"conflict_policy":"close_and_new"}"#),
            ),
        ];
        let send = |route: (&str, &str, Option<&str>), peer: [u8; 4], headers: &[(&str, &str)]| {
            let (method, uri, body) = route;
            let mut builder = Request::builder().method(method).uri(uri);
            if !headers.iter().any(|(name, _)| *name == "host") {
                builder = builder.header(header::HOST, "127.0.0.1:19765");
            }
            for (name, value) in headers {
                builder = builder.header(*name, *value);
            }
            let body = match body {
                Some(json) => {
                    builder = builder.header(header::CONTENT_TYPE, "application/json");
                    Body::from(json.to_owned())
                }
                None => Body::empty(),
            };
            let mut request = builder.body(body).unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from((peer, 50_000))));
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                (
                    status,
                    body["error"].as_str().unwrap_or_default().to_string(),
                )
            }
        };

        // The CLI (no Origin, no Sec-Fetch-Site) and the page itself.
        let targets = routes[0];
        assert_eq!(send(targets, [127, 0, 0, 1], &[]).await.0, StatusCode::OK);
        assert_eq!(
            send(
                targets,
                [127, 0, 0, 1],
                &[("sec-fetch-site", "same-origin")]
            )
            .await
            .0,
            StatusCode::OK
        );

        for route in routes {
            let (method, uri, _) = route;
            // A peer on the network, as the LAN listener sees it.
            assert_eq!(
                send(route, [192, 168, 1, 50], &[]).await,
                (StatusCode::FORBIDDEN, "local_only".to_string()),
                "{method} {uri}"
            );
            let refused: [&[(&str, &str)]; 5] = [
                // The Meshy website and another local page.
                &[("origin", "https://www.meshy.ai")],
                &[("origin", "http://localhost:3000")],
                &[("sec-fetch-site", "cross-site")],
                // A name that reaches this gateway only by DNS rebinding.
                &[
                    ("host", "rebind.example:19765"),
                    ("origin", "http://rebind.example:19765"),
                ],
                &[
                    ("host", "rebind.example:19765"),
                    ("sec-fetch-site", "same-origin"),
                ],
            ];
            for headers in refused {
                assert_eq!(
                    send(route, [127, 0, 0, 1], headers).await,
                    (StatusCode::FORBIDDEN, "origin_not_allowed".to_string()),
                    "{method} {uri} {headers:?}"
                );
            }
        }
    }

    /// The same body limit as the website's `/webapp/v1/import`, not the
    /// framework's 2 MiB default.
    #[tokio::test]
    async fn admin_import_bodies_over_one_mebibyte_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let app = build_gateway_router_with_admin(gs.clone(), Some(AdminState::new(gs)), "/admin");
        let limit = crate::gateway::import::IMPORT_JSON_BODY_LIMIT;
        for (size, expected) in [
            (limit, StatusCode::BAD_REQUEST),
            (limit + 1, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            // `{"pad":"…"}`: valid JSON that fails validation before any download.
            let body = format!(r#"{{"pad":"{}"}}"#, "x".repeat(size - 10));
            assert_eq!(body.len(), size);
            let mut request = Request::builder()
                .method("POST")
                .uri("/admin/api/imports/import")
                .header(header::HOST, "127.0.0.1:19765")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, size)
                .body(Body::from(body))
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50_000))));
            let status = app.clone().oneshot(request).await.unwrap().status();
            assert_eq!(status, expected, "{size} bytes");
        }
    }

    /// A link's ticket leaves the gateway only in the import request a
    /// confirmation hands to the page: the list of links, every refusal and
    /// the logs never show it, from queueing the link to its import. The
    /// import of a link confirmed without a Meshy account waits for one,
    /// then goes on by itself.
    #[tokio::test]
    async fn link_imports_show_and_log_no_ticket() {
        use crate::gateway::import::test_logs::Logs;
        use crate::gateway::import::testing::{MockAnswer, MockRedeemer, send, ticket};
        use axum::http::Method;
        use meshy_dcc_cloud::SignIn;

        let (logs, guard) = Logs::capture();
        let dir = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let fx = ContractFixture::start(&gs).await;
        let redeemer = MockRedeemer::signed_in();
        redeemer.set_sign_in(SignIn::SignedOut);
        let t = ticket(9);
        redeemer.answer(&t, MockAnswer::Url(fx.cdn_url("/hero.glb")));
        let admin = AdminState::new(gs.clone()).with_imports(
            fx.import_service(&gs)
                .with_ticket_redeemer(redeemer.clone()),
        );
        let app = build_gateway_router_with_admin(gs, Some(admin), "/admin");
        let ticket_body = &t[4..];
        let mut shown = Vec::new();
        let mut call = async |method: Method, uri: &str, body: Option<Value>| {
            let (status, answer) = send(&app, method, uri, body.as_ref()).await;
            shown.push(format!("{uri} {status} {answer}"));
            (status, answer)
        };

        // Refused links, an earlier link's parameters included.
        for refused in [
            json!({"dcc_type": "blender", "ticket": t, "region": "us"}),
            json!({"dcc_type": "blender", "ticket": format!("{t}x"), "region": "global"}),
            json!({"dcc_type": "_x", "ticket": t, "region": "global", "format": "glb"}),
            json!({"dcc_type": "blender", "ticket": t, "region": "global", "name": "../x"}),
        ] {
            let (status, _) = call(Method::POST, "/admin/api/pending-imports", Some(refused)).await;
            assert_eq!(status, 400);
        }
        let (status, queued) = call(
            Method::POST,
            "/admin/api/pending-imports",
            Some(json!({
                "request_id": "link-9",
                "dcc_type": "blender",
                "ticket": t,
                "region": "global",
                "name": "Hero",
                "format": "fbx",
                "conflict_policy": "close_and_new",
            })),
        )
        .await;
        assert_eq!(status, 201, "{queued}");
        // The queued link keeps neither the format nor the conflict policy
        // an earlier link carried.
        for key in ["format", "conflict_policy"] {
            assert!(queued["item"].get(key).is_none(), "{key}: {queued}");
        }
        let id = queued["item"]["id"].as_str().unwrap().to_string();
        call(Method::GET, "/admin/api/pending-imports", None).await;
        let (status, _) = call(
            Method::POST,
            "/admin/api/pending-imports/no-such-link/confirm",
            None,
        )
        .await;
        assert_eq!(status, 404);
        let (status, _) = call(
            Method::POST,
            &format!("/admin/api/pending-imports/{id}/confirm"),
            Some(json!({"conflict_policy": "overwrite_all"})),
        )
        .await;
        assert_eq!(status, 400);

        // Only the confirmation's import request carries the ticket.
        let (status, confirmed) = send(
            &app,
            Method::POST,
            &format!("/admin/api/pending-imports/{id}/confirm"),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, 200, "{confirmed}");
        assert_eq!(confirmed["import_request"]["ticket"], t.as_str());
        assert!(
            confirmed["import_request"].get("format").is_none(),
            "{confirmed}"
        );
        let request = confirmed["import_request"].clone();
        let (status, accepted) = call(
            Method::POST,
            "/admin/api/imports/import",
            Some(request.clone()),
        )
        .await;
        assert_eq!(status, 202, "{accepted}");
        let job_id = accepted["job_id"].as_str().unwrap().to_string();
        let job_uri = format!("/admin/api/imports/jobs/{job_id}");
        let mut job = Value::Null;
        for _ in 0..500 {
            job = call(Method::GET, &job_uri, None).await.1;
            if job["stage"] == "awaiting_account" || job["status"] != "running" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(job["stage"], "awaiting_account", "{job}");
        assert_eq!(job["account_issue"], "account_not_linked", "{job}");
        call(Method::GET, "/admin/api/pending-imports", None).await;
        assert!(redeemer.redeems().is_empty(), "no account, no redeem");
        redeemer.set_sign_in(SignIn::SignedIn {
            id: "sign-in-2".into(),
        });
        for _ in 0..500 {
            job = call(Method::GET, &job_uri, None).await.1;
            if job["status"] != "running" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(job["status"], "ok", "{job}");
        assert_eq!(redeemer.redeemed(), std::slice::from_ref(&t));
        call(Method::GET, "/admin/api/pending-imports", None).await;
        // The same request again, and the link once its import ended.
        let (status, _) = call(Method::POST, "/admin/api/imports/import", Some(request)).await;
        assert_eq!(status, 202);
        call(
            Method::POST,
            &format!("/admin/api/pending-imports/{id}/dismiss"),
            None,
        )
        .await;
        call(
            Method::POST,
            &format!("/admin/api/pending-imports/{id}/confirm"),
            None,
        )
        .await;
        drop(guard);

        for answer in &shown {
            assert!(!answer.contains(ticket_body), "{answer}");
        }
        let logged = logs.text();
        assert!(
            logged.contains("import waits for a Meshy account"),
            "{logged}"
        );
        assert!(!logged.contains(ticket_body), "{logged}");
    }

    #[tokio::test]
    async fn unfinished_admin_imports_and_pending_links_keep_the_gateway_busy() {
        use crate::gateway::admin::application::cloud::EnqueuePendingImportBody;
        use crate::gateway::import::jobs::{Admission, JobRecord};
        use crate::gateway::import::types::{JobStatus, ValidatedImportRequest};
        use crate::gateway::lifecycle::assert_activity_parity;

        let dir = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let admin = AdminState::new(gs.clone());
        let imports = admin.imports().clone();
        let jobs = imports.jobs().clone();
        let pending = admin.pending_imports.clone();
        let account = admin.account.clone();
        let app = build_gateway_router_with_admin(gs, Some(admin), "/admin");
        assert_eq!(assert_activity_parity(&app, false).await["state"], "idle");

        // A sign-in waiting for the browser keeps the callback listener up.
        account
            .start_link(meshy_dcc_cloud::Region::Global)
            .await
            .unwrap();
        assert_eq!(assert_activity_parity(&app, false).await["state"], "busy");
        account.cancel_link();
        assert_eq!(assert_activity_parity(&app, false).await["state"], "idle");

        let request = ValidatedImportRequest {
            request_id: "request-fixture".into(),
            dcc_type: "blender".into(),
            instance_id: None,
            source: crate::gateway::import::AssetSource::Url {
                url: "https://assets.meshy.ai/models/1/crate.glb".into(),
                format: "glb".into(),
            },
            name: None,
            animation: None,
            conflict_policy: Default::default(),
            auto_launch_confirmed: true,
            interactive: true,
        };
        let record = JobRecord::running(&request, "launching_host");
        let job_id = record.job_id.clone();
        assert!(matches!(jobs.admit(record), Admission::Inserted(_)));
        assert_eq!(assert_activity_parity(&app, false).await["state"], "busy");
        assert_eq!(assert_activity_parity(&app, true).await["state"], "idle");
        for (status, expected) in [(JobStatus::NeedsAction, "busy"), (JobStatus::Ok, "idle")] {
            jobs.update(&job_id, |job| job.status = status);
            assert_eq!(assert_activity_parity(&app, false).await["state"], expected);
        }

        // A link waiting for confirmation counts too, website imports off or on.
        pending
            .enqueue(
                EnqueuePendingImportBody {
                    request_id: None,
                    dcc_type: "blender".into(),
                    ticket: Some("mdt_BwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSY".into()),
                    region: Some("global".into()),
                    name: None,
                },
                &imports,
            )
            .unwrap();
        assert_eq!(assert_activity_parity(&app, false).await["state"], "busy");
    }

    mod link_attempts {
        use axum::Json;
        use axum::extract::{Path, State};

        use super::*;
        use crate::gateway::admin::application::cloud::{
            ConfirmPendingImportBody, EnqueuePendingImportBody, PendingImportStatus,
            handle_pending_imports_confirm, handle_pending_imports_dismiss,
            handle_pending_imports_list,
        };
        use crate::gateway::import::jobs::{Admission, JobRecord};
        use crate::gateway::import::types::{
            AssetSource, ImportTicket, InstalledDccInfo, JobStatus, ValidatedImportRequest,
        };
        use crate::gateway::import::{HostError, ImportHost, IndexedTool};

        const TICKET: &str = "mdt_BwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSY";
        const OTHER_TICKET: &str = "mdt_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

        fn enqueue(admin: &AdminState, request_id: &str) -> String {
            enqueue_ticket(admin, request_id, TICKET)
        }

        fn enqueue_ticket(admin: &AdminState, request_id: &str, ticket: &str) -> String {
            admin
                .pending_imports
                .enqueue(
                    EnqueuePendingImportBody {
                        request_id: Some(request_id.into()),
                        dcc_type: "blender".into(),
                        ticket: Some(ticket.into()),
                        region: Some("global".into()),
                        name: None,
                    },
                    admin.imports(),
                )
                .unwrap()
                .id
        }

        async fn read(response: axum::response::Response) -> (StatusCode, Value) {
            let status = response.status();
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }

        async fn try_confirm(
            admin: &AdminState,
            id: &str,
            body: ConfirmPendingImportBody,
        ) -> (StatusCode, Value) {
            read(
                handle_pending_imports_confirm(
                    State(admin.clone()),
                    Path(id.into()),
                    Some(Json(body)),
                )
                .await,
            )
            .await
        }

        async fn confirm(admin: &AdminState, id: &str, body: ConfirmPendingImportBody) -> Value {
            let (status, answer) = try_confirm(admin, id, body).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            answer
        }

        /// The IDs of the links the page lists.
        async fn listed(admin: &AdminState) -> Vec<String> {
            let (status, list) =
                read(handle_pending_imports_list(State(admin.clone())).await).await;
            assert_eq!(status, StatusCode::OK);
            assert!(!list.to_string().contains(TICKET), "{list}");
            list["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_str().unwrap().to_string())
                .collect()
        }

        /// End job `job_id` now, as its work would.
        fn end(admin: &AdminState, job_id: &str) {
            end_at(admin, job_id, std::time::SystemTime::now());
        }

        /// End job `job_id` as if its work ended at `ended`.
        fn end_at(admin: &AdminState, job_id: &str, ended: std::time::SystemTime) {
            let ago = std::time::SystemTime::now()
                .duration_since(ended)
                .unwrap_or_default();
            admin.imports().jobs().update(job_id, |job| {
                job.status = JobStatus::Error;
                job.code = Some("download_failed".into());
                job.finished_at = tokio::time::Instant::now().checked_sub(ago);
            });
        }

        /// The start of Unix second `second`.
        fn unix(second: u64) -> std::time::SystemTime {
            std::time::UNIX_EPOCH + Duration::from_secs(second)
        }

        /// Admit a job for a confirmation's import request, as submitting it would.
        fn admit(admin: &AdminState, confirmed: &Value) -> String {
            let submitted = &confirmed["import_request"];
            let text = |key: &str| submitted[key].as_str().map(str::to_string);
            let request = ValidatedImportRequest {
                request_id: text("request_id").unwrap(),
                dcc_type: "blender".into(),
                instance_id: text("instance_id"),
                source: AssetSource::Ticket(ImportTicket::new(text("ticket").unwrap())),
                name: None,
                animation: None,
                conflict_policy: Default::default(),
                auto_launch_confirmed: false,
                interactive: true,
            };
            let record = JobRecord::running(&request, "downloading");
            let job_id = record.job_id.clone();
            assert!(matches!(
                admin.imports().jobs().admit(record),
                Admission::Inserted(_)
            ));
            job_id
        }

        fn body(
            policy: Option<&str>,
            instance: Option<&str>,
            new_attempt: bool,
        ) -> ConfirmPendingImportBody {
            ConfirmPendingImportBody {
                conflict_policy: policy.map(Into::into),
                instance_id: instance.map(Into::into),
                new_attempt: Some(new_attempt),
                ..Default::default()
            }
        }

        fn request_id(confirmed: &Value) -> String {
            confirmed["import_request"]["request_id"]
                .as_str()
                .unwrap()
                .to_string()
        }

        /// A reloaded page shows the link's default choices again. Confirming
        /// then names the job the card's current attempt started, instead of
        /// a request with those choices that the job's request ID would refuse.
        #[tokio::test]
        async fn confirming_a_link_again_names_the_job_its_attempt_started() {
            let dir = tempfile::tempdir().unwrap();
            let admin = AdminState::new(gateway_state(dir.path()));
            let id = enqueue(&admin, "send-42");

            // The first attempt's job failed; the user retries with another
            // policy.
            let first = confirm(&admin, &id, body(Some("ask"), None, false)).await;
            assert!(first.get("job_id").is_none(), "{first}");
            end(&admin, &admit(&admin, &first));
            let retry = confirm(&admin, &id, body(Some("import_resource"), None, true)).await;
            assert!(retry.get("job_id").is_none(), "{retry}");
            assert_eq!(
                retry["import_request"]["conflict_policy"],
                "import_resource"
            );
            let job_id = admit(&admin, &retry);

            // The reloaded page confirms with its default policy.
            let reloaded = confirm(&admin, &id, body(Some("ask"), None, false)).await;
            assert_eq!(reloaded["job_id"], job_id.as_str(), "{reloaded}");
            assert_eq!(request_id(&reloaded), request_id(&retry));
            // A window that still offers a new attempt (its own job ended)
            // gets the running one: a new attempt would hide it.
            let stale = confirm(&admin, &id, body(Some("ask"), None, true)).await;
            assert_eq!(stale["job_id"], job_id.as_str(), "{stale}");
            assert_eq!(request_id(&stale), request_id(&retry));
            end(&admin, &job_id);
            let next = confirm(&admin, &id, body(Some("ask"), None, true)).await;
            assert!(next.get("job_id").is_none(), "{next}");
            assert_ne!(request_id(&next), request_id(&retry));
        }

        /// A link's import never runs under the link's own request ID, so a
        /// card of a reopened link neither follows nor collides with the job
        /// of an earlier card: its first confirmation starts its own attempt.
        #[tokio::test]
        async fn a_reopened_link_starts_its_own_attempt() {
            let dir = tempfile::tempdir().unwrap();
            let admin = AdminState::new(gateway_state(dir.path()));
            let first_card = enqueue(&admin, "send-7");
            let first = confirm(&admin, &first_card, body(None, Some("aaaa1111"), false)).await;
            assert_ne!(request_id(&first), "send-7");
            let job_id = admit(&admin, &first);
            let again = confirm(&admin, &first_card, body(None, Some("aaaa1111"), false)).await;
            assert_eq!(again["job_id"], job_id.as_str(), "{again}");
            admin.pending_imports.set_status(
                &first_card,
                PendingImportStatus::Dismissed,
                admin.imports(),
            );

            let second_card = enqueue(&admin, "send-7");
            assert_ne!(second_card, first_card);
            let reopened = confirm(&admin, &second_card, body(None, Some("bbbb2222"), false)).await;
            assert!(reopened.get("job_id").is_none(), "{reopened}");
            assert_ne!(request_id(&reopened), "send-7");
            assert_ne!(request_id(&reopened), request_id(&first));
            let own_job = admit(&admin, &reopened);
            let followed = confirm(&admin, &second_card, body(None, None, false)).await;
            assert_eq!(followed["job_id"], own_job.as_str(), "{followed}");
        }

        /// The fifteen minutes to confirm a link limit starting its import,
        /// not following it: a link whose window closes while its import
        /// runs or waits for a decision stays listed, also for a reloaded
        /// page, until the user dismisses it. Its ticket starts no new
        /// import.
        #[tokio::test]
        async fn a_link_whose_window_closes_while_its_import_runs_stays_listed() {
            let dir = tempfile::tempdir().unwrap();
            let admin = AdminState::new(gateway_state(dir.path()));
            let id = enqueue(&admin, "send-90");
            let first = confirm(&admin, &id, body(None, None, false)).await;
            let job_id = admit(&admin, &first);
            admin.pending_imports.expire(&id, 1);

            assert_eq!(listed(&admin).await, [id.as_str()]);
            let followed = confirm(&admin, &id, body(None, None, false)).await;
            assert_eq!(followed["job_id"], job_id.as_str(), "{followed}");
            assert_eq!(request_id(&followed), request_id(&first));

            let (status, refused) = try_confirm(&admin, &id, body(None, None, true)).await;
            assert_eq!(status, StatusCode::GONE, "{refused}");
            assert_eq!(refused["error"], "ticket_expired", "{refused}");
            assert!(!refused.to_string().contains(TICKET), "{refused}");
            let still = confirm(&admin, &id, body(None, None, false)).await;
            assert_eq!(still["job_id"], job_id.as_str(), "{still}");

            // Opening the same link again finds this card; a link with that
            // request ID and a new ticket is a new card with its own window.
            assert_eq!(enqueue(&admin, "send-90"), id);
            let fresh = enqueue_ticket(&admin, "send-90", OTHER_TICKET);
            assert_ne!(fresh, id);
            assert_eq!(listed(&admin).await, [fresh.as_str(), id.as_str()]);
            admin.pending_imports.set_status(
                &fresh,
                PendingImportStatus::Dismissed,
                admin.imports(),
            );

            // Waiting for the user's decision (a Painter project, say).
            admin.imports().jobs().update(&job_id, |job| {
                job.status = JobStatus::NeedsAction;
            });
            assert_eq!(listed(&admin).await, [id.as_str()]);
            let waiting = confirm(&admin, &id, body(None, None, false)).await;
            assert_eq!(waiting["job_id"], job_id.as_str(), "{waiting}");

            // It ended after the window closed: the page still finds the
            // link, to show how its import ended, until it is dismissed.
            end(&admin, &job_id);
            assert_eq!(listed(&admin).await, [id.as_str()]);
            let ended = confirm(&admin, &id, body(None, None, false)).await;
            assert_eq!(ended["job_id"], job_id.as_str(), "{ended}");
            let (status, _) = try_confirm(&admin, &id, body(None, None, true)).await;
            assert_eq!(status, StatusCode::GONE);
            let (status, dismissed) =
                read(handle_pending_imports_dismiss(State(admin.clone()), Path(id.clone())).await)
                    .await;
            assert_eq!(status, StatusCode::OK, "{dismissed}");
            assert!(listed(&admin).await.is_empty());
        }

        /// The list names the job the link's current attempt started, so a
        /// reloaded page follows it (and cancels the job, not only the card)
        /// without confirming again.
        #[tokio::test]
        async fn the_list_names_the_job_of_the_links_current_attempt() {
            let dir = tempfile::tempdir().unwrap();
            let admin = AdminState::new(gateway_state(dir.path()));
            let id = enqueue(&admin, "send-96");
            let listed_job = |list: &Value| list["items"][0].get("job_id").cloned();
            let list = || async {
                read(handle_pending_imports_list(State(admin.clone())).await)
                    .await
                    .1
            };

            assert_eq!(listed_job(&list().await), None);
            let first = confirm(&admin, &id, body(None, None, false)).await;
            assert_eq!(listed_job(&list().await), None);
            let job_id = admit(&admin, &first);
            admin.imports().jobs().update(&job_id, |job| {
                job.stage = "awaiting_account".into();
            });
            assert_eq!(listed_job(&list().await), Some(json!(job_id)));

            // A new attempt, once that job ended, has no job until it is
            // submitted.
            end(&admin, &job_id);
            confirm(&admin, &id, body(None, None, true)).await;
            assert_eq!(listed_job(&list().await), None);
        }

        /// A link whose import has not ended is not dismissed, so no page
        /// hides an import that can still reach the scene: the page follows
        /// the import and cancels it there, or decides (or cancels) a job
        /// that waits for a decision. Dismissing never cancels a job, so a
        /// page that clears a link after its import ended cannot stop a newer
        /// attempt.
        #[tokio::test]
        async fn a_link_whose_import_runs_is_not_dismissed() {
            let dir = tempfile::tempdir().unwrap();
            let admin = AdminState::new(gateway_state(dir.path()));
            let dismiss = |id: &str| {
                let (admin, id) = (admin.clone(), id.to_string());
                async move { read(handle_pending_imports_dismiss(State(admin), Path(id)).await).await }
            };

            let waiting = enqueue(&admin, "send-97");
            let job_id = admit(
                &admin,
                &confirm(&admin, &waiting, body(None, None, false)).await,
            );
            admin.imports().jobs().update(&job_id, |job| {
                job.stage = "awaiting_account".into();
            });
            let (status, answer) = dismiss(&waiting).await;
            assert_eq!(status, StatusCode::CONFLICT, "{answer}");
            assert_eq!(answer["error"], "import_running", "{answer}");
            assert_eq!(
                admin.imports().job(&job_id).unwrap().status,
                JobStatus::Running
            );
            assert_eq!(listed(&admin).await, [waiting.as_str()]);

            // Once it has ended, the link is dismissed.
            end(&admin, &job_id);
            let (status, answer) = dismiss(&waiting).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(
                admin.imports().job(&job_id).unwrap().code.as_deref(),
                Some("download_failed")
            );
            assert!(listed(&admin).await.is_empty());

            let deciding = enqueue(&admin, "send-98");
            let job_id = admit(
                &admin,
                &confirm(&admin, &deciding, body(None, None, false)).await,
            );
            admin.imports().jobs().update(&job_id, |job| {
                job.status = JobStatus::NeedsAction;
            });
            let (status, answer) = dismiss(&deciding).await;
            assert_eq!(status, StatusCode::CONFLICT, "{answer}");
            assert_eq!(answer["error"], "import_running", "{answer}");
            assert_eq!(
                admin.imports().job(&job_id).unwrap().status,
                JobStatus::NeedsAction
            );
            assert_eq!(listed(&admin).await, [deciding.as_str()]);
        }

        async fn dismiss(admin: &AdminState, id: &str) -> (StatusCode, Value) {
            read(handle_pending_imports_dismiss(State(admin.clone()), Path(id.into())).await).await
        }

        /// An [`ImportHost`] with Blender installed and not running. Finding
        /// the live instances waits for the test (`entered`, then
        /// `release`), and starting Blender never ends.
        #[derive(Default)]
        struct SlowDiscovery {
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }

        #[async_trait::async_trait]
        impl ImportHost for SlowDiscovery {
            async fn live_instances(&self) -> Vec<ServiceEntry> {
                self.entered.notify_one();
                self.release.notified().await;
                Vec::new()
            }
            fn instance_status(&self, _: &ServiceEntry) -> String {
                unreachable!()
            }
            fn is_safe_target(&self, _: &ServiceEntry) -> bool {
                unreachable!()
            }
            fn indexed_tools(&self, _: uuid::Uuid) -> Vec<IndexedTool> {
                unreachable!()
            }
            fn installed_hosts(&self) -> Vec<InstalledDccInfo> {
                vec![InstalledDccInfo {
                    dcc_type: "blender".into(),
                    display_name: "Blender".into(),
                    adapter_version: Some("0.1.4".into()),
                    per_project: false,
                    can_auto_launch: true,
                    installed: true,
                    ..InstalledDccInfo::default()
                }]
            }
            async fn launch_host(&self, _: &str) -> Result<Option<String>, HostError> {
                std::future::pending().await
            }
            async fn load_skill(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
                unreachable!()
            }
            async fn call_tool(
                &self,
                _: &ServiceEntry,
                _: &str,
                _: &str,
                _: Value,
                _: &str,
                _: Duration,
            ) -> Result<Value, HostError> {
                unreachable!()
            }
        }

        fn slow_admin(dir: &std::path::Path) -> (AdminState, Arc<SlowDiscovery>) {
            let host = Arc::new(SlowDiscovery::default());
            let imports = ImportService::new(host.clone(), AssetFetcher::new());
            (
                AdminState::new(gateway_state(dir)).with_imports(imports),
                host,
            )
        }

        fn starting_blender() -> ConfirmPendingImportBody {
            ConfirmPendingImportBody {
                auto_launch_confirmed: Some(true),
                ..Default::default()
            }
        }

        /// A confirmation hands the page the import to submit, and admitting
        /// it takes a moment (finding the live instances). Until the import
        /// has a job, or is refused, its link stays, also when another window
        /// dismisses it meanwhile: the link then names the job, so every
        /// page follows the import, and opening the link again finds it
        /// instead of offering the ticket a second time.
        #[tokio::test]
        async fn a_link_whose_import_is_being_submitted_is_not_dismissed() {
            let dir = tempfile::tempdir().unwrap();
            let (admin, host) = slow_admin(dir.path());
            let id = enqueue(&admin, "send-80");
            let confirmed = confirm(&admin, &id, starting_blender()).await;
            assert!(confirmed.get("job_id").is_none(), "{confirmed}");

            // Before the page submits it.
            let (status, answer) = dismiss(&admin, &id).await;
            assert_eq!(status, StatusCode::CONFLICT, "{answer}");
            assert_eq!(answer["error"], "import_running", "{answer}");
            assert_eq!(listed(&admin).await, [id.as_str()]);

            // While the gateway admits it.
            let submitting = tokio::spawn({
                let imports = admin.imports().clone();
                let request = confirmed["import_request"].clone();
                async move { imports.submit(&request, "/admin/api/imports").await }
            });
            host.entered.notified().await;
            let (status, answer) = dismiss(&admin, &id).await;
            assert_eq!(status, StatusCode::CONFLICT, "{answer}");
            assert_eq!(answer["error"], "import_running", "{answer}");
            assert_eq!(enqueue(&admin, "send-80"), id);
            // A window that still offers a new attempt gets this one.
            let stale = confirm(&admin, &id, body(None, None, true)).await;
            assert_eq!(request_id(&stale), request_id(&confirmed));

            host.release.notify_one();
            let accepted = submitting.await.unwrap().unwrap();
            assert_eq!(accepted.request_id, request_id(&confirmed));
            let (_, list) = read(handle_pending_imports_list(State(admin.clone())).await).await;
            assert_eq!(list["items"][0]["id"], id.as_str(), "{list}");
            assert_eq!(
                list["items"][0]["job_id"],
                accepted.job_id.as_str(),
                "{list}"
            );
            let (status, answer) = dismiss(&admin, &id).await;
            assert_eq!(status, StatusCode::CONFLICT, "{answer}");
            assert_eq!(enqueue(&admin, "send-80"), id);
            let again = confirm(&admin, &id, starting_blender()).await;
            assert_eq!(again["job_id"], accepted.job_id.as_str(), "{again}");

            // It ended: the link stays until dismissed, and opening it again
            // still finds it.
            end(&admin, &accepted.job_id);
            assert_eq!(enqueue(&admin, "send-80"), id);
            let (status, answer) = dismiss(&admin, &id).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert!(listed(&admin).await.is_empty());
        }

        /// A link whose window closes while its import is being submitted
        /// stays, so the page follows the job the import gets; its ticket
        /// starts no other import.
        #[tokio::test]
        async fn a_link_whose_window_closes_while_its_import_is_submitted_stays_listed() {
            let dir = tempfile::tempdir().unwrap();
            let (admin, host) = slow_admin(dir.path());
            let id = enqueue(&admin, "send-83");
            let confirmed = confirm(&admin, &id, starting_blender()).await;
            let submitting = tokio::spawn({
                let imports = admin.imports().clone();
                let request = confirmed["import_request"].clone();
                async move { imports.submit(&request, "/admin/api/imports").await }
            });
            host.entered.notified().await;
            admin.pending_imports.expire(&id, 1);
            assert_eq!(listed(&admin).await, [id.as_str()]);
            let (status, _) = try_confirm(&admin, &id, body(None, None, true)).await;
            assert_eq!(status, StatusCode::GONE);

            host.release.notify_one();
            let accepted = submitting.await.unwrap().unwrap();
            assert_eq!(listed(&admin).await, [id.as_str()]);
            let followed = confirm(&admin, &id, body(None, None, false)).await;
            assert_eq!(followed["job_id"], accepted.job_id.as_str(), "{followed}");
        }

        /// A confirmation whose import is refused (Blender is not running and
        /// starting it was not confirmed) holds its link no longer.
        #[tokio::test]
        async fn a_link_whose_import_was_refused_is_dismissed() {
            let dir = tempfile::tempdir().unwrap();
            let (admin, host) = slow_admin(dir.path());
            let id = enqueue(&admin, "send-81");
            let confirmed = confirm(&admin, &id, ConfirmPendingImportBody::default()).await;
            host.release.notify_one();
            let refused = admin
                .imports()
                .submit(&confirmed["import_request"], "/admin/api/imports")
                .await
                .unwrap_err();
            assert_eq!(refused.body.code, "host_not_running");

            let (status, answer) = dismiss(&admin, &id).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert!(listed(&admin).await.is_empty());
        }

        /// A confirmation whose page never submits the import (it closed, or
        /// lost the gateway) holds its link only a short while.
        #[tokio::test(start_paused = true)]
        async fn a_link_whose_import_is_never_submitted_is_dismissed_after_a_while() {
            let dir = tempfile::tempdir().unwrap();
            let admin = AdminState::new(gateway_state(dir.path()));
            let id = enqueue(&admin, "send-82");
            confirm(&admin, &id, body(None, None, false)).await;

            let hold = crate::gateway::import::SUBMIT_HOLD;
            assert!(hold <= Duration::from_secs(30), "{hold:?}");
            tokio::time::advance(hold - Duration::from_secs(1)).await;
            let (status, answer) = dismiss(&admin, &id).await;
            assert_eq!(status, StatusCode::CONFLICT, "{answer}");
            assert_eq!(listed(&admin).await, [id.as_str()]);

            tokio::time::advance(Duration::from_secs(1)).await;
            let (status, answer) = dismiss(&admin, &id).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert!(listed(&admin).await.is_empty());
        }

        /// A link whose import waits for a Meshy account when the link's
        /// window closes stays listed, so its card goes on offering to
        /// connect the account and to cancel. Cancelled, the import ends and
        /// the link stays to show that; its ticket starts no new import.
        #[tokio::test]
        async fn a_link_whose_window_closes_while_its_import_waits_for_an_account_can_be_cancelled()
        {
            let dir = tempfile::tempdir().unwrap();
            let admin = AdminState::new(gateway_state(dir.path()));
            let id = enqueue(&admin, "send-95");
            let job_id = admit(&admin, &confirm(&admin, &id, body(None, None, false)).await);
            admin.imports().jobs().update(&job_id, |job| {
                job.stage = "awaiting_account".into();
                job.account_issue = Some("account_not_linked".into());
            });
            admin.pending_imports.expire(&id, 1);

            assert_eq!(listed(&admin).await, [id.as_str()]);
            let followed = confirm(&admin, &id, body(None, None, false)).await;
            assert_eq!(followed["job_id"], job_id.as_str(), "{followed}");
            let waiting = admin.imports().job(&job_id).unwrap();
            assert_eq!(waiting.stage, "awaiting_account");
            assert_eq!(waiting.account_issue.as_deref(), Some("account_not_linked"));

            let cancelled = admin.imports().cancel(&job_id).unwrap();
            assert_eq!(cancelled.status, JobStatus::Error);
            assert_eq!(cancelled.code.as_deref(), Some("cancelled"));
            assert_eq!(cancelled.retryable, Some(true));

            assert_eq!(listed(&admin).await, [id.as_str()]);
            let ended = confirm(&admin, &id, body(None, None, false)).await;
            assert_eq!(ended["job_id"], job_id.as_str(), "{ended}");
            let (status, refused) = try_confirm(&admin, &id, body(None, None, true)).await;
            assert_eq!(status, StatusCode::GONE, "{refused}");
            assert_eq!(refused["error"], "ticket_expired", "{refused}");
        }

        /// An import that ends within the second its link's window closes
        /// still ran when it closed: the link stays to show how it ended.
        #[tokio::test]
        async fn a_link_whose_import_ends_just_after_its_window_closes_stays_listed() {
            let dir = tempfile::tempdir().unwrap();
            let admin = AdminState::new(gateway_state(dir.path()));

            let id = enqueue(&admin, "send-94");
            let job_id = admit(&admin, &confirm(&admin, &id, body(None, None, false)).await);
            let closed = admin.pending_imports.expire(&id, 1);
            end_at(&admin, &job_id, unix(closed) + Duration::from_millis(400));

            assert_eq!(listed(&admin).await, [id.as_str()]);
            let (status, answer) = try_confirm(&admin, &id, body(None, None, true)).await;
            assert_eq!(status, StatusCode::GONE, "{answer}");
        }

        /// A link with no import running when its window closes goes away
        /// as before: one never confirmed, one whose import was refused at
        /// once, and one whose import ended in time.
        #[tokio::test]
        async fn a_link_with_no_import_running_goes_when_its_window_closes() {
            let dir = tempfile::tempdir().unwrap();
            let (admin, host) = slow_admin(dir.path());

            let unconfirmed = enqueue(&admin, "send-91");
            let refused = enqueue(&admin, "send-92");
            let confirmed = confirm(&admin, &refused, body(None, None, false)).await;
            host.release.notify_one();
            admin
                .imports()
                .submit(&confirmed["import_request"], "/admin/api/imports")
                .await
                .unwrap_err();
            let ended = enqueue(&admin, "send-93");
            let job_id = admit(
                &admin,
                &confirm(&admin, &ended, body(None, None, false)).await,
            );
            for id in [&unconfirmed, &refused, &ended] {
                admin.pending_imports.expire(id, 0);
            }
            let closed = admin.pending_imports.expire(&ended, 0);
            end_at(&admin, &job_id, unix(closed) - Duration::from_millis(300));

            assert!(listed(&admin).await.is_empty());
            for id in [&unconfirmed, &refused, &ended] {
                for new_attempt in [false, true] {
                    let (status, answer) =
                        try_confirm(&admin, id, body(None, None, new_attempt)).await;
                    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
                    assert!(!answer.to_string().contains(TICKET), "{answer}");
                }
            }
        }
    }

    #[tokio::test]
    async fn dropping_the_router_releases_the_gateway_state() {
        let dir = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let ingress = Arc::downgrade(&gs.ingress);
        let admin = AdminState::new(gs.clone());
        let app = build_gateway_router_with_admin(gs, Some(admin), "/admin");
        drop(app);
        assert!(
            ingress.upgrade().is_none(),
            "an activity probe keeps the gateway state alive"
        );
    }

    #[tokio::test]
    async fn root_route_redirects_to_admin_preserving_query_params() {
        let dir = tempfile::tempdir().unwrap();
        let gw = gateway_state(dir.path());
        let admin = AdminState::new(gw.clone());
        let app = build_gateway_router_with_admin(gw, Some(admin), "/admin");

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/?tab=connectors&dcc=blender")
                    .header(header::HOST, "127.0.0.1:19765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            resp.headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/admin?tab=connectors&dcc=blender")
        );
        let _ = to_bytes(resp.into_body(), 1024).await;
    }
}

#[tokio::test]
async fn resolving_a_conflict_reuses_the_downloaded_asset() {
    let reg_dir = tempfile::tempdir().unwrap();
    let staging_dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(reg_dir.path());

    // The CDN counts downloads: resolving must not download again.
    let downloads = Arc::new(AtomicUsize::new(0));
    let counter = downloads.clone();
    let (cdn_port, _stop_cdn) = spawn(Router::new().route(
        "/asset.glb",
        get(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                b"glTF\x02\x00\x00\x00painter-mesh-bytes".to_vec()
            }
        }),
    ))
    .await;

    // A single-project host: `ask` gets `needs_action`, `close_and_new` imports.
    let seen_paths = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let seen = seen_paths.clone();
    let (adapter_port, _stop_adapter) = spawn(Router::new().route("/health", get(|| async { "ok" })).route(
        "/mcp",
        post(move |axum::Json(rpc): axum::Json<Value>| {
            let seen = seen.clone();
            async move {
                let id = rpc.get("id").cloned().unwrap_or(json!(1));
                let args = rpc
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or_default();
                let body = match rpc.pointer("/params/name").and_then(Value::as_str) {
                    Some("painter_import_to_scene__import_to_scene") => {
                        let path = args
                            .pointer("/descriptor/variants/0/local_path")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        assert!(std::path::Path::new(&path).is_file(), "{path}");
                        seen.lock().push(path);
                        if args["extra"]["conflict_policy"] == "ask" {
                            json!({"success": false, "message": "A project is open", "context": {
                                "success": false,
                                "imported_nodes": [],
                                "error_message": "A project is open",
                                "extra": {"needs_action": {
                                    "code": "project_already_open",
                                    "message": "A project is open",
                                    "details": {"dirty": false, "allowed_policies": ["close_and_new", "import_resource"]}
                                }}
                            }})
                        } else {
                            assert_eq!(args["extra"]["conflict_policy"], "close_and_new");
                            json!({"success": true, "message": "Imported", "context": {
                                "success": true,
                                "imported_nodes": ["Material_01", "Material_02"],
                                "warnings": [],
                                "extra": {}
                            }})
                        }
                    }
                    _ => json!({"loaded": true}),
                };
                axum::Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"content": [{"type": "text", "text": body.to_string()}], "isError": false}
                }))
            }
        }),
    ))
    .await;

    let mut entry = ServiceEntry::new("substance3d-painter", "127.0.0.1", adapter_port);
    entry.display_name = Some("Painter-Hero".into());
    entry.metadata.insert(
        "mcp_url".into(),
        format!("http://127.0.0.1:{adapter_port}/mcp"),
    );
    entry.extras.insert(
        "capabilities".into(),
        json!({"scene_import": {
            "version": 1,
            "skill": "painter-import-to-scene",
            "tool": "painter_import_to_scene__import_to_scene",
            "formats": ["glb"],
            "accepts_animation": false,
            "max_file_size_mb": 64,
            "supports_project_open_options": true
        }}),
    );
    let instance_id = entry.instance_id.to_string();
    gs.registry.register(entry).unwrap();

    let host = GatewayImportHost::new(gs.clone()).with_installed_hosts(Arc::new(Vec::new));
    let service = ImportService::new(
        Arc::new(host),
        AssetFetcher::for_loopback_test(
            vec!["127.0.0.1".to_string()],
            Some(vec![cdn_port]),
            staging_dir.path().to_path_buf(),
            1024 * 1024,
            2 * 1024 * 1024,
        ),
    );

    let accepted = service
        .submit(
            &json!({
                "request_id": "req-painter-1",
                "dcc_type": "substance3d-painter",
                "instance_id": instance_id,
                "url": format!("http://127.0.0.1:{cdn_port}/asset.glb"),
                "format": "glb",
                "name": "HeroModel",
                "conflict_policy": "ask"
            }),
            "/imports",
        )
        .await
        .unwrap();
    assert_eq!(accepted.stage, "downloading");
    assert!(service.is_busy());

    let job = settle(&service, &accepted.job_id).await;
    assert_eq!(job["status"], "needs_action", "{job}");
    assert_eq!(job["details"]["dirty"], false);
    assert!(
        service.is_busy(),
        "a job waiting for the user is unfinished"
    );

    let resolved = service.resolve(&accepted.job_id, "close_and_new").unwrap();
    let ResolveOutcome::Resumed(resolved) = resolved else {
        panic!("close_and_new resumes the import");
    };
    assert_eq!(resolved.stage, "importing");
    let job = settle(&service, &accepted.job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["readback"]["imported_count"], 2);
    assert!(!service.is_busy());

    assert_eq!(downloads.load(Ordering::SeqCst), 1);
    let paths = seen_paths.lock().clone();
    assert_eq!(paths.len(), 2);
    assert_eq!(paths[0], paths[1]);
}

#[tokio::test]
async fn the_default_service_takes_only_meshy_cdn_urls() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let service = ImportService::for_gateway(&gs);
    assert_eq!(
        service.ui_url().as_deref(),
        Some("http://127.0.0.1:19765/admin")
    );
    let body = |url: &str| json!({"dcc_type": "cinema4d", "url": url, "format": "glb"});

    // An allowlisted URL passes validation and reaches target selection.
    let err = service
        .submit(&body("https://assets.meshy.ai/models/1/a.glb"), "/imports")
        .await
        .unwrap_err();
    assert_eq!(err.body.code, "adapter_not_installed");

    for (url, code) in [
        ("https://evil.example/a.glb", "invalid_url"),
        ("http://assets.meshy.ai/a.glb", "invalid_url"),
        ("http://127.0.0.1:9/a.glb", "invalid_url"),
    ] {
        let err = service.submit(&body(url), "/imports").await.unwrap_err();
        assert_eq!(err.status.as_u16(), 400, "{url}");
        assert_eq!(err.body.code, code, "{url}: {}", err.body.message);
    }
}
