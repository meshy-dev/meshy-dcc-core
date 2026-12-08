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

    #[tokio::test]
    async fn unfinished_admin_imports_and_pending_links_keep_the_gateway_busy() {
        use crate::gateway::admin::application::cloud::EnqueuePendingImportBody;
        use crate::gateway::import::jobs::{Admission, JobRecord};
        use crate::gateway::import::types::{JobStatus, ValidatedImportRequest};
        use crate::gateway::lifecycle::assert_activity_parity;

        let dir = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let admin = AdminState::new(gs.clone());
        let jobs = admin.imports().jobs().clone();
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
            source: crate::gateway::import::AssetSource::Url(
                "https://assets.meshy.ai/models/1/crate.glb".into(),
            ),
            format: "glb".into(),
            name: None,
            animation: None,
            conflict_policy: Default::default(),
            auto_launch_confirmed: true,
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
            .enqueue(EnqueuePendingImportBody {
                request_id: None,
                dcc_type: "blender".into(),
                ticket: Some("mdt_BwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSY".into()),
                region: Some("global".into()),
                format: Some("glb".into()),
                name: None,
                instance_id: None,
                conflict_policy: None,
                animation: None,
            })
            .unwrap();
        assert_eq!(assert_activity_parity(&app, false).await["state"], "busy");
    }

    mod link_attempts {
        use axum::Json;
        use axum::extract::{Path, State};

        use super::*;
        use crate::gateway::admin::application::cloud::{
            ConfirmPendingImportBody, EnqueuePendingImportBody, PendingImportStatus,
            handle_pending_imports_confirm,
        };
        use crate::gateway::import::jobs::{Admission, JobRecord};
        use crate::gateway::import::types::{AssetSource, ImportTicket, ValidatedImportRequest};

        const TICKET: &str = "mdt_BwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSY";

        fn enqueue(admin: &AdminState, request_id: &str) -> String {
            admin
                .pending_imports
                .enqueue(EnqueuePendingImportBody {
                    request_id: Some(request_id.into()),
                    dcc_type: "blender".into(),
                    ticket: Some(TICKET.into()),
                    region: Some("global".into()),
                    format: Some("glb".into()),
                    name: None,
                    instance_id: None,
                    conflict_policy: None,
                    animation: None,
                })
                .unwrap()
                .id
        }

        async fn confirm(admin: &AdminState, id: &str, body: ConfirmPendingImportBody) -> Value {
            let response = handle_pending_imports_confirm(
                State(admin.clone()),
                Path(id.into()),
                Some(Json(body)),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice(&bytes).unwrap()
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
                format: text("format").unwrap(),
                name: None,
                animation: None,
                conflict_policy: Default::default(),
                auto_launch_confirmed: false,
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
            let next = confirm(&admin, &id, body(Some("ask"), None, true)).await;
            assert!(next.get("job_id").is_none(), "{next}");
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
            admin
                .pending_imports
                .set_status(&first_card, PendingImportStatus::Dismissed);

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
