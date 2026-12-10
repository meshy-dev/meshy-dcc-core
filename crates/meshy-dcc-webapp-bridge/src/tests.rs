//! `/webapp/v1/*` through the gateway's loopback extension mount: the shared
//! import contract, the switch, origin isolation, preflight, the loopback-only
//! listener and activity reporting.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tower::ServiceExt;

use meshy_dcc_gateway::GatewayState;
use meshy_dcc_gateway::account::{AccountConfig, GatewayAccount};
use meshy_dcc_gateway::build_gateway_router;
use meshy_dcc_gateway::extension::mount_loopback_extensions;
use meshy_dcc_gateway::import::testing::{
    ContractFixture, IMPORT_CONTRACT_GOLDEN, MockAnswer, MockRedeemer, Recorder, assert_golden,
    gateway_state, run_shared_cases, send, spawn, ticket,
};
use meshy_dcc_gateway::import::{
    AssetFetcher, GatewayImportHost, IMPORT_PROTOCOL_VERSION, ImportService, InstallCommand,
    InstalledDccInfo,
};
use meshy_dcc_transport::discovery::types::ServiceEntry;

use super::{AccountLinkResponse, WEBAPP_PROTOCOL_VERSION, WebappBridge, import_enabled_from};

const SWITCH_GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/webapp-v1-switch-contract.json"
);

/// The gateway's loopback router with `bridge` mounted.
pub(crate) fn loopback_router(gs: &GatewayState, bridge: WebappBridge) -> Router {
    mount_loopback_extensions(build_gateway_router(gs.clone()), gs, &[Arc::new(bridge)])
}

async fn read(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let resp = app.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, headers, value)
}

fn browser(method: Method, uri: &str, origin: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:19765")
        .header(header::ORIGIN, origin)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[test]
fn website_imports_are_off_unless_turned_on() {
    for off in [
        None,
        Some(""),
        Some("0"),
        Some("false"),
        Some("no"),
        Some("off"),
        Some("2"),
    ] {
        assert!(!import_enabled_from(off), "{off:?}");
    }
    for on in ["1", "true", "TRUE", "yes", "on", " On "] {
        assert!(import_enabled_from(Some(on)), "{on}");
    }
}

#[tokio::test]
async fn webapp_v1_import_routes_match_the_golden_contract() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let fx = ContractFixture::start(&gs).await;
    // The URL form, which the development exception allows.
    let app = loopback_router(
        &gs,
        WebappBridge::new(true)
            .allowing_urls(true)
            .with_import_service(fx.import_service(&gs)),
    );
    let mut records = run_shared_cases(&app, "/webapp/v1", &fx).await;
    // The one difference from the local routes: a website import's source is
    // a ticket, so a request without a source is missing its ticket.
    let missing = records
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|record| record["case"] == "import/missing-source")
        .unwrap();
    assert_eq!(
        missing["response"],
        json!({"status": "error", "code": "missing_ticket", "message": "ticket is required", "retryable": false})
    );
    missing["response"]["code"] = json!("missing_source");
    missing["response"]["message"] = json!("ticket or url is required");
    assert_golden(IMPORT_CONTRACT_GOLDEN, &records);
}

/// The instance of the contract's `/status` example.
const EXAMPLE_BLENDER: &str = "5f0c2a1e-8b1d-4c3e-9f6a-2d7b9e0c4a11";

/// `/webapp/v1` over the local state of the contract's `/status` example:
/// Blender running with a connector that declares scene import, Maya running
/// with a connector too old to declare it, Houdini installed and launchable,
/// Unity installed in a project, 3ds Max published for this system and not
/// installed, and no Meshy account. `dir` holds the registry, staging and
/// credentials.
fn contract_example(dir: &std::path::Path, enabled: bool) -> Router {
    let mut gs = gateway_state(&dir.join("registry"));
    gs.server_version = "0.4.0".to_string();
    let mut blender = ServiceEntry::new("blender", "127.0.0.1", 9);
    blender.instance_id = uuid::Uuid::parse_str(EXAMPLE_BLENDER).unwrap();
    blender.version = Some("4.5.1".to_string());
    blender.display_name = Some("Blender (city.blend)".to_string());
    blender.extras.insert(
        "capabilities".into(),
        json!({"scene_import": {
            "version": 1,
            "skill": "blender-import-to-scene",
            "tool": "blender_import_to_scene__import_to_scene",
            "formats": ["glb", "fbx", "obj"],
            "accepts_animation": true,
            "max_file_size_mb": 1024,
            "supports_project_open_options": false
        }}),
    );
    let mut maya = ServiceEntry::new("maya", "127.0.0.1", 9);
    maya.registered_at = std::time::SystemTime::now() - Duration::from_secs(120);
    maya.version = Some("2025".to_string());
    for entry in [blender, maya] {
        gs.registry.register(entry).unwrap();
    }
    let installed = |dcc: &str, per_project: bool| InstalledDccInfo {
        dcc_type: dcc.to_string(),
        display_name: dcc.to_string(),
        adapter_version: Some("0.1.3".to_string()),
        per_project,
        can_auto_launch: !per_project,
        installed: true,
    };
    let installed = vec![
        installed("blender", false),
        installed("houdini", false),
        installed("maya", false),
        installed("unity", true),
    ];
    let catalog = [
        ("3dsmax", false),
        ("blender", false),
        ("houdini", false),
        ("maya", false),
        ("unity", true),
    ]
    .map(|(dcc, per_project)| InstallCommand {
        dcc_type: dcc.to_string(),
        per_project,
        install_command: String::new(),
    })
    .to_vec();
    let host = GatewayImportHost::new(gs.clone())
        .with_installed_hosts(Arc::new(move || installed.clone()));
    let fetcher = AssetFetcher::for_loopback_test(
        vec!["127.0.0.1".to_string()],
        Some(vec![9]),
        dir.join("staging"),
        1024,
        1024,
    );
    loopback_router(
        &gs,
        WebappBridge::new(enabled)
            .with_import_service(ImportService::new(Arc::new(host), fetcher))
            .with_account(signed_out_account(&dir.join("credentials")))
            .with_installable_connectors(catalog),
    )
}

#[tokio::test]
async fn webapp_v1_switch_and_status_match_the_golden_contract() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let fx = ContractFixture::start(&gs).await;
    let mut records = Vec::new();
    let account_dir = tempfile::tempdir().unwrap();
    for enabled in [true, false] {
        let tag = if enabled { "on" } else { "off" };
        // The contract's `/status` example, as it is.
        let example_dir = tempfile::tempdir().unwrap();
        let example = contract_example(example_dir.path(), enabled);
        let mut r = Recorder::new(&example, "/webapp/v1", &fx);
        r.case(&format!("{tag}/status"), Method::GET, "/status", None)
            .await;
        records.extend(r.into_records());

        let app = loopback_router(
            &gs,
            WebappBridge::new(enabled)
                .with_import_service(fx.import_service(&gs))
                .with_account(signed_out_account(account_dir.path())),
        );
        let mut r = Recorder::new(&app, "/webapp/v1", &fx);
        if !enabled {
            r.case(
                "off/import",
                Method::POST,
                "/import",
                Some(
                    json!({"dcc_type": "blender", "url": fx.cdn_url("/hero.glb"), "format": "glb"}),
                ),
            )
            .await;
            r.case(
                "off/account-link",
                Method::POST,
                "/account/link",
                Some(json!({"region": "global"})),
            )
            .await;
            r.case(
                "off/resolve",
                Method::POST,
                "/jobs/job-unknown/resolve",
                Some(json!({"conflict_policy": "close_and_new"})),
            )
            .await;
            r.case("off/jobs", Method::GET, "/jobs/job-unknown", None)
                .await;
            r.case("off/targets-instance-count", Method::GET, "/targets", None)
                .await;
            // Keep only the count: the full targets body is in the shared golden file.
            let last = r.records_mut().last_mut().unwrap();
            let count = last["response"]["instances"].as_array().map_or(0, Vec::len);
            last["response"] = json!({"instances": count});
        }
        records.extend(r.into_records());
    }
    assert_golden(SWITCH_GOLDEN, &Value::Array(records));
}

#[tokio::test]
async fn webapp_import_bodies_over_one_mebibyte_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let app = loopback_router(&gs, WebappBridge::new(true));
    let limit = meshy_dcc_gateway::import::IMPORT_JSON_BODY_LIMIT;
    for (size, expected) in [
        (limit, StatusCode::BAD_REQUEST),
        (limit + 1, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        // `{"pad":"…"}`: valid JSON that fails validation before any download.
        let body = format!(r#"{{"pad":"{}"}}"#, "x".repeat(size - 10));
        assert_eq!(body.len(), size);
        let mut request = browser(
            Method::POST,
            "/webapp/v1/import",
            "https://www.meshy.ai",
            &body,
        );
        request
            .headers_mut()
            .insert(header::CONTENT_LENGTH, size.into());
        let (status, _, _) = read(&app, request).await;
        assert_eq!(status, expected, "{size} bytes");
    }
}

#[tokio::test]
async fn webapp_routes_answer_only_on_the_loopback_listener() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let local = loopback_router(&gs, WebappBridge::new(true));
    // The LAN listener serves the gateway router without loopback extensions.
    let remote = build_gateway_router(gs.clone());
    let request = |method: Method, uri: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "192.168.1.50:29765")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(if uri.ends_with("/import") { "{}" } else { "" }))
            .unwrap()
    };

    let (status, _, _) = read(&local, request(Method::GET, "/webapp/v1/status")).await;
    assert_eq!(status, StatusCode::OK);
    for (method, uri) in [
        (Method::GET, "/webapp/v1/status"),
        (Method::GET, "/webapp/v1/targets"),
        (Method::POST, "/webapp/v1/import"),
        (Method::GET, "/webapp/v1/jobs/job-1"),
        (Method::POST, "/webapp/v1/jobs/job-1/resolve"),
    ] {
        let (status, _, _) = read(&remote, request(method.clone(), uri)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
    // A website preflight on the LAN listener gets only the gateway's own
    // CORS answer, which grants the website nothing.
    let preflight = Request::builder()
        .method(Method::OPTIONS)
        .uri("/webapp/v1/import")
        .header(header::HOST, "192.168.1.50:29765")
        .header(header::ORIGIN, "https://www.meshy.ai")
        .header("access-control-request-method", "POST")
        .header("access-control-request-private-network", "true")
        .body(Body::empty())
        .unwrap();
    let (_, headers, _) = read(&remote, preflight).await;
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    assert!(
        headers
            .get("access-control-allow-private-network")
            .is_none()
    );
    let (status, _, _) = read(&remote, request(Method::GET, "/health")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn origin_isolation_blocks_meshy_origin_on_core_routes_and_allows_webapp_routes() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let app = loopback_router(&gs, WebappBridge::new(false));

    // The website's origin gets 403 on the gateway's own routes.
    for (method, uri, body) in [
        (
            Method::POST,
            "/v1/call",
            r#"{"tool_slug":"blender.scene.list","arguments":{}}"#,
        ),
        (
            Method::POST,
            "/mcp",
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        ),
        (Method::GET, "/health", ""),
    ] {
        let (status, _, _) = read(&app, browser(method, uri, "https://www.meshy.ai", body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    }

    // ... and 200 with CORS and Private Network Access headers on `/webapp/v1`.
    for uri in ["/webapp/v1/status", "/webapp/v1/targets"] {
        let (status, headers, body) =
            read(&app, browser(Method::GET, uri, "https://www.meshy.ai", "")).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(
            headers
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("https://www.meshy.ai")
        );
        assert_eq!(
            headers
                .get("access-control-allow-private-network")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        // `/status` has the website's own version; the import routes shared
        // with the management page keep theirs.
        let version = if uri.ends_with("/status") {
            WEBAPP_PROTOCOL_VERSION
        } else {
            IMPORT_PROTOCOL_VERSION
        };
        assert_eq!(body["protocol_version"], version, "{uri}");
    }
    assert_eq!((WEBAPP_PROTOCOL_VERSION, IMPORT_PROTOCOL_VERSION), (3, 2));

    // Any other origin gets 403 everywhere and no CORS header.
    for (method, uri) in [
        (Method::POST, "/v1/call"),
        (Method::POST, "/mcp"),
        (Method::GET, "/webapp/v1/status"),
        (Method::GET, "/webapp/v1/targets"),
        (Method::OPTIONS, "/webapp/v1/import"),
    ] {
        let (status, headers, body) =
            read(&app, browser(method, uri, "https://evil.example", "")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert!(
            headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "{uri}"
        );
        if uri.starts_with("/webapp/") {
            assert_eq!(body["retryable"], false, "{uri}: {body}");
        }
    }

    // DNS rebinding: a non-loopback Host is refused even with the website's origin.
    let rebind = Request::builder()
        .uri("/webapp/v1/status")
        .header(header::HOST, "rebind.evil.example:19765")
        .header(header::ORIGIN, "https://www.meshy.ai")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = read(&app, rebind).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn options_preflight_on_webapp_import_returns_cors_and_pna_headers() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let app = loopback_router(&gs, WebappBridge::new(true));
    let request = Request::builder()
        .method(Method::OPTIONS)
        .uri("/webapp/v1/import")
        .header(header::HOST, "127.0.0.1:19765")
        .header(header::ORIGIN, "https://www.meshy.ai")
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "Content-Type, X-Meshy-Request-Id",
        )
        .header("access-control-request-private-network", "true")
        .body(Body::empty())
        .unwrap();

    let (status, headers, _) = read(&app, request).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    assert_eq!(
        header("access-control-allow-origin"),
        Some("https://www.meshy.ai")
    );
    assert_eq!(
        header("access-control-allow-methods"),
        Some("GET, POST, OPTIONS")
    );
    assert_eq!(
        header("access-control-allow-headers"),
        Some("Content-Type, Accept, X-Meshy-Request-Id")
    );
    assert_eq!(header("access-control-allow-private-network"), Some("true"));
}

/// While website imports are on, an unfinished website import keeps the
/// gateway busy; while they are off, the bridge adds nothing to the check.
#[tokio::test]
async fn unfinished_website_imports_keep_the_gateway_busy() {
    let activity = |app: Router| async move {
        let request = Request::get("/v1/activity").body(Body::empty()).unwrap();
        let (status, _, body) = read(&app, request).await;
        assert_eq!(status, StatusCode::OK);
        body["state"].as_str().unwrap().to_string()
    };

    // A CDN that answers after a while keeps the job in `downloading`.
    let (cdn_port, _stop) = spawn(Router::new().route(
        "/slow.glb",
        get(|| async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            b"glTF\x02\x00\x00\x00slow".to_vec()
        }),
    ))
    .await;
    // The adapter reports no work of its own, so the gateway's activity
    // check reaches the import probe.
    let health = json!({"activity": {"pending_jobs": 0, "running_jobs": 0}});
    let (adapter_port, _stop_adapter) = spawn(Router::new().route("/health", get(move || async move { axum::Json(health) })).route(
        "/mcp",
        post(|axum::Json(rpc): axum::Json<Value>| async move {
            let id = rpc.get("id").cloned().unwrap_or(json!(1));
            let body = json!({
                "success": true,
                "context": {"success": true, "imported_nodes": ["Slow"], "warnings": []}
            });
            axum::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"content": [{"type": "text", "text": body.to_string()}], "isError": false}
            }))
        }),
    ))
    .await;

    for enabled in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let mut entry = meshy_dcc_transport::discovery::types::ServiceEntry::new(
            "blender",
            "127.0.0.1",
            adapter_port,
        );
        entry.metadata.insert(
            "mcp_url".into(),
            format!("http://127.0.0.1:{adapter_port}/mcp"),
        );
        entry.extras.insert(
            "capabilities".into(),
            json!({"scene_import": {
                "version": 1,
                "skill": "blender-import-to-scene",
                "tool": "blender_import_to_scene__import_to_scene",
                "formats": ["glb"]
            }}),
        );
        gs.registry.register(entry).unwrap();
        let service = ImportService::new(
            Arc::new(GatewayImportHost::new(gs.clone()).with_installed_hosts(Arc::new(Vec::new))),
            AssetFetcher::for_loopback_test(
                vec!["127.0.0.1".to_string()],
                Some(vec![cdn_port]),
                staging.path().to_path_buf(),
                1024 * 1024,
                2 * 1024 * 1024,
            ),
        );
        let app = loopback_router(
            &gs,
            WebappBridge::new(enabled).with_import_service(service.clone()),
        );
        assert_eq!(activity(app.clone()).await, "idle");

        let body = json!({
            "dcc_type": "blender",
            "url": format!("http://127.0.0.1:{cdn_port}/slow.glb"),
            "format": "glb"
        });
        // Started on the service directly: with imports off the route refuses it.
        let accepted = service.submit(&body, "/webapp/v1").await.unwrap();
        let busy = if enabled { "busy" } else { "idle" };
        assert_eq!(activity(app.clone()).await, busy, "enabled={enabled}");

        for _ in 0..250 {
            let job = service.job(&accepted.job_id).unwrap();
            if serde_json::to_value(job.status).unwrap() != "running" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!service.is_busy());
        assert_eq!(activity(app).await, "idle");
    }
}

/// A website import whose file Meshy is still preparing is unfinished work:
/// the gateway stays busy, so a temporary gateway does not exit.
#[tokio::test]
async fn a_website_import_being_prepared_keeps_the_gateway_busy() {
    let redeemer = MockRedeemer::signed_in();
    redeemer.answer(&ticket(30), MockAnswer::Preparing(Duration::from_secs(2)));
    assert_busy_in_stage(redeemer, "preparing").await;
}

/// So is a website import waiting for a Meshy account.
#[tokio::test]
async fn a_website_import_waiting_for_an_account_keeps_the_gateway_busy() {
    let redeemer = MockRedeemer::signed_in();
    redeemer.set_sign_in(meshy_dcc_cloud::SignIn::SignedOut);
    assert_busy_in_stage(redeemer.clone(), "awaiting_account").await;
    assert!(redeemer.redeemed().is_empty(), "Meshy was asked");
}

/// Import ticket 30 into a Blender instance through the website routes, with
/// `redeemer`: once the job is in `stage`, the gateway is busy.
async fn assert_busy_in_stage(redeemer: Arc<MockRedeemer>, stage: &str) {
    // The adapter reports no work of its own, so the gateway's activity
    // check reaches the import probe.
    let health = json!({"activity": {"pending_jobs": 0, "running_jobs": 0}});
    let (adapter_port, _stop_adapter) =
        spawn(Router::new().route("/health", get(move || async move { axum::Json(health) }))).await;
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let mut entry = meshy_dcc_transport::discovery::types::ServiceEntry::new(
        "blender",
        "127.0.0.1",
        adapter_port,
    );
    entry.extras.insert(
        "capabilities".into(),
        json!({"scene_import": {
            "version": 1,
            "skill": "blender-import-to-scene",
            "tool": "blender_import_to_scene__import_to_scene",
            "formats": ["glb"]
        }}),
    );
    gs.registry.register(entry).unwrap();
    let service = ImportService::new(
        Arc::new(GatewayImportHost::new(gs.clone()).with_installed_hosts(Arc::new(Vec::new))),
        AssetFetcher::for_loopback_test(
            vec!["127.0.0.1".to_string()],
            None,
            staging.path().to_path_buf(),
            1024 * 1024,
            2 * 1024 * 1024,
        ),
    )
    .with_ticket_redeemer(redeemer);
    let app = loopback_router(&gs, WebappBridge::new(true).with_import_service(service));
    let activity = || async {
        let request = Request::get("/v1/activity").body(Body::empty()).unwrap();
        let (status, _, body) = read(&app, request).await;
        assert_eq!(status, StatusCode::OK);
        body["state"].as_str().unwrap().to_string()
    };
    assert_eq!(activity().await, "idle");

    let (status, accepted) = send(
        &app,
        Method::POST,
        "/webapp/v1/import",
        Some(&json!({"dcc_type": "blender", "ticket": ticket(30)})),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let path = format!("/webapp/v1/jobs/{}", accepted["job_id"].as_str().unwrap());
    let mut job = Value::Null;
    for _ in 0..250 {
        job = send(&app, Method::GET, &path, None).await.1;
        if job["stage"] == stage {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(job["status"], "running", "{job}");
    assert_eq!(job["stage"], stage, "{job}");
    assert_eq!(activity().await, "busy");
}

#[tokio::test]
async fn dropping_the_router_releases_the_gateway_state() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let ingress = Arc::downgrade(&gs.ingress);
    let app = loopback_router(&gs, WebappBridge::new(true));
    drop(gs);
    drop(app);
    assert!(
        ingress.upgrade().is_none(),
        "an activity probe keeps the gateway state alive"
    );
}

/// Wait until the job leaves `running`.
async fn settled(app: &Router, job_id: &str) -> Value {
    for _ in 0..250 {
        let (_, job) = send(app, Method::GET, &format!("/webapp/v1/jobs/{job_id}"), None).await;
        if job["status"] != "running" {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("job {job_id} did not settle");
}

/// A resolve the bridge refuses (website imports off, or a foreign origin)
/// leaves the waiting job as it was.
#[tokio::test]
async fn a_refused_resolve_leaves_the_job_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let fx = ContractFixture::start(&gs).await;
    let redeemer = MockRedeemer::signed_in();
    redeemer.answer(&ticket(1), MockAnswer::Url(fx.cdn_url("/hero.glb")));
    let service = fx.import_service(&gs).with_ticket_redeemer(redeemer);
    let on = loopback_router(
        &gs,
        WebappBridge::new(true).with_import_service(service.clone()),
    );
    let off = loopback_router(&gs, WebappBridge::new(false).with_import_service(service));

    let (status, accepted) = send(
        &on,
        Method::POST,
        "/webapp/v1/import",
        Some(&json!({
            "dcc_type": "substance3d-painter", "ticket": ticket(1), "format": "glb"
        })),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job_id = accepted["job_id"].as_str().unwrap().to_string();
    let waiting = settled(&on, &job_id).await;
    assert_eq!(waiting["status"], "needs_action", "{waiting}");
    let staged = fx.staged_dirs();
    assert_eq!(staged.len(), 1, "{staged:?}");
    let resolve = format!("/webapp/v1/jobs/{job_id}/resolve");

    let (status, error) = send(
        &off,
        Method::POST,
        &resolve,
        Some(&json!({"conflict_policy": "import_resource"})),
    )
    .await;
    assert_eq!(status, 403, "{error}");
    assert_eq!(error["code"], "import_not_enabled");
    assert_eq!(error["retryable"], false);
    let (status, _, body) = read(
        &on,
        browser(
            Method::POST,
            &resolve,
            "https://evil.example",
            r#"{"conflict_policy":"cancel"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (_, job) = send(&on, Method::GET, &format!("/webapp/v1/jobs/{job_id}"), None).await;
    assert_eq!(job["status"], "needs_action", "{job}");
    assert_eq!(job["details"], waiting["details"]);
    assert_eq!(fx.adapter_calls().len(), 1, "nothing was imported");
    assert!(staged[0].exists(), "the staged files are kept");

    let (status, job) = send(
        &on,
        Method::POST,
        &resolve,
        Some(&json!({"conflict_policy": "cancel"})),
    )
    .await;
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["code"], "cancelled");
    assert!(!staged[0].exists(), "a cancelled job's files are removed");
}

/// Website imports name a Meshy archive's textures by channel for the
/// connector.
#[tokio::test]
async fn website_imports_pass_archive_textures_by_channel() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let fx = ContractFixture::start(&gs).await;
    let redeemer = MockRedeemer::signed_in();
    redeemer.answer(
        &ticket(2),
        MockAnswer::Asset {
            url: fx.cdn_url("/bundle.zip"),
            format: "fbx".into(),
            animation: false,
        },
    );
    let app = loopback_router(
        &gs,
        WebappBridge::new(true)
            .with_import_service(fx.import_service(&gs).with_ticket_redeemer(redeemer)),
    );
    let (status, accepted) = send(
        &app,
        Method::POST,
        "/webapp/v1/import",
        Some(&json!({
            "dcc_type": "blender", "ticket": ticket(2), "format": "fbx"
        })),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job = settled(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["format"], "fbx");
    let calls = fx.adapter_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let descriptor = &calls[0]["arguments"]["descriptor"];
    let model = descriptor["variants"][0]["local_path"].as_str().unwrap();
    assert!(model.ends_with("model.fbx"), "{model}");
    let textures = descriptor["extra"]["textures"]
        .as_object()
        .expect("textures");
    assert_eq!(textures.len(), 1, "{textures:?}");
    let base_color = std::path::Path::new(textures["base_color"].as_str().unwrap());
    assert!(
        base_color.ends_with("textures/base_color.png"),
        "{base_color:?}"
    );
    assert!(base_color.is_absolute());
}

/// An account with its credentials in `dir` (none yet).
fn signed_out_account(dir: &std::path::Path) -> GatewayAccount {
    GatewayAccount::new(AccountConfig {
        token_store_dir: Some(dir.to_path_buf()),
        disable_env_api_key: true,
        ..AccountConfig::default()
    })
}

const USER: &str = "3f2c9d0e-8a7b-4c1d-9e2f-3a4b5c6d7e8f";

/// A refused renewal and a sign-in declined on the website's sign-in page
/// both leave the account unconnected.
#[tokio::test]
async fn a_refused_renewal_and_a_declined_sign_in_leave_the_account_unconnected() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let creds = tempfile::tempdir().unwrap();
    let account = signed_out_account(creds.path());
    let app = loopback_router(&gs, WebappBridge::new(true).with_account(account.clone()));

    let marker = meshy_dcc_cloud::ReauthMarker {
        reauth_required: true,
        region: meshy_dcc_gateway::account::Region::Global,
        user_id: Some(USER.to_string()),
        generation: 2,
    };
    std::fs::write(
        account.token_store().auth_path(),
        serde_json::to_vec(&marker).unwrap(),
    )
    .unwrap();
    let (_, body) = send(&app, Method::GET, "/webapp/v1/status", None).await;
    assert_eq!(body["account_connected"], false, "{body}");
    assert!(!body.to_string().contains(USER));

    // Declined on the authorization page.
    let (status, link) = send(
        &app,
        Method::POST,
        "/webapp/v1/account/link",
        Some(&json!({"region": "global"})),
    )
    .await;
    assert_eq!(status, 200, "{link}");
    let address = link["redirect_uri"]
        .as_str()
        .and_then(|uri| uri.strip_prefix("http://"))
        .and_then(|rest| rest.strip_suffix("/callback"))
        .unwrap()
        .to_string();
    let query = format!(
        "error=access_denied&state={}&iss=https%3A%2F%2Fapi.meshy.ai",
        link["state"].as_str().unwrap()
    );
    tokio::task::spawn_blocking(move || {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /callback?{query} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut page = String::new();
        stream.read_to_string(&mut page).unwrap();
    })
    .await
    .unwrap();
    for _ in 0..100 {
        if !account.link_pending() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!account.link_pending());
    assert_eq!(account.view().link_error, Some("access_denied"));
    let (_, body) = send(&app, Method::GET, "/webapp/v1/status", None).await;
    assert_eq!(body["account_connected"], false, "{body}");
}

/// `/webapp/v1/import` takes a ticket, also while no account is connected:
/// the job waits for one. A download URL only under the development
/// exception, without the account.
#[tokio::test]
async fn website_imports_take_tickets_and_refuse_urls() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let fx = ContractFixture::start(&gs).await;
    let redeemer = MockRedeemer::signed_in();
    redeemer.answer(&ticket(3), MockAnswer::Url(fx.cdn_url("/hero.glb")));
    let service = fx
        .import_service(&gs)
        .with_ticket_redeemer(redeemer.clone());
    let app = loopback_router(
        &gs,
        WebappBridge::new(true).with_import_service(service.clone()),
    );
    let url_body = json!({"dcc_type": "blender", "url": fx.cdn_url("/hero.glb"), "format": "glb"});

    let (status, error) = send(&app, Method::POST, "/webapp/v1/import", Some(&url_body)).await;
    assert_eq!(status, 400, "{error}");
    assert_eq!(error["code"], "forbidden_field");

    redeemer.set_sign_in(meshy_dcc_cloud::SignIn::SignedOut);
    let ticket_body = json!({"dcc_type": "blender", "ticket": ticket(3), "format": "glb"});
    let (status, accepted) =
        send(&app, Method::POST, "/webapp/v1/import", Some(&ticket_body)).await;
    assert_eq!(status, 202, "{accepted}");
    let path = format!("/webapp/v1/jobs/{}", accepted["job_id"].as_str().unwrap());
    let mut job = Value::Null;
    for _ in 0..250 {
        job = send(&app, Method::GET, &path, None).await.1;
        if job["stage"] == "awaiting_account" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(job["status"], "running", "{job}");
    assert_eq!(job["account_issue"], "account_not_linked", "{job}");
    assert!(redeemer.redeemed().is_empty(), "Meshy was asked");

    // Signing in continues the same job.
    redeemer.set_sign_in(meshy_dcc_cloud::SignIn::SignedIn {
        id: "sign-in-2".to_string(),
    });
    let job = settled(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert!(!job.to_string().contains("mdt_"));
    assert_eq!(redeemer.redeemed(), vec![ticket(3)]);

    // The development exception: URLs too, and no account needed for them.
    redeemer.set_sign_in(meshy_dcc_cloud::SignIn::SignedOut);
    let dev = loopback_router(
        &gs,
        WebappBridge::new(true)
            .allowing_urls(true)
            .with_import_service(service),
    );
    let (status, accepted) = send(&dev, Method::POST, "/webapp/v1/import", Some(&url_body)).await;
    assert_eq!(status, 202, "{accepted}");
    let mut both = url_body.clone();
    both["ticket"] = json!(ticket(3));
    let (status, error) = send(&dev, Method::POST, "/webapp/v1/import", Some(&both)).await;
    assert_eq!(status, 400);
    assert_eq!(error["code"], "invalid_payload");
}

/// A website import without a source is missing its ticket, also under the
/// development exception that accepts URLs.
#[tokio::test]
async fn a_website_import_without_a_source_misses_its_ticket() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let fx = ContractFixture::start(&gs).await;
    let service = fx
        .import_service(&gs)
        .with_ticket_redeemer(MockRedeemer::signed_in());
    for allow_url in [false, true] {
        let app = loopback_router(
            &gs,
            WebappBridge::new(true)
                .allowing_urls(allow_url)
                .with_import_service(service.clone()),
        );
        for body in [
            json!({"dcc_type": "blender"}),
            json!({"dcc_type": "blender", "ticket": null}),
            json!({"dcc_type": "blender", "format": "glb"}),
            json!({"dcc_type": "blender", "format": "glb", "ticket": null}),
        ] {
            let (status, error) = send(&app, Method::POST, "/webapp/v1/import", Some(&body)).await;
            assert_eq!(status, 400, "allow_url={allow_url} {body}");
            assert_eq!(
                error["code"], "missing_ticket",
                "allow_url={allow_url} {body}"
            );
        }
    }
}

/// The website's `format` is still accepted, but a ticket's format is the
/// one Meshy picks from the connector's when the job redeems it.
#[tokio::test]
async fn a_website_ticket_import_uses_the_redeemed_format() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let fx = ContractFixture::start(&gs).await;
    let redeemer = MockRedeemer::signed_in();
    let service = fx
        .import_service(&gs)
        .with_ticket_redeemer(redeemer.clone());
    let app = loopback_router(&gs, WebappBridge::new(true).with_import_service(service));
    for (n, format) in [None, Some("obj"), Some("glb")].into_iter().enumerate() {
        let t = ticket(20 + n as u32);
        redeemer.answer(
            &t,
            MockAnswer::Asset {
                url: fx.cdn_url("/bundle.zip"),
                format: "fbx".into(),
                animation: false,
            },
        );
        let mut body = json!({"dcc_type": "blender", "ticket": t});
        if let Some(format) = format {
            body["format"] = json!(format);
        }
        let (status, accepted) = send(&app, Method::POST, "/webapp/v1/import", Some(&body)).await;
        assert_eq!(status, 202, "{format:?}: {accepted}");
        let job = settled(&app, accepted["job_id"].as_str().unwrap()).await;
        assert_eq!(job["status"], "ok", "{format:?}: {job}");
        assert_eq!(job["format"], "fbx", "{format:?}");
    }
    assert_eq!(
        redeemer.formats_sent(),
        vec![vec!["glb".to_string(), "fbx".to_string()]; 3]
    );
}

/// `POST /webapp/v1/account/link`: off when website imports are off, strict about its
/// body, answering at once with what the website's sign-in page needs.
#[tokio::test]
async fn account_link_starts_or_reuses_a_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let creds = tempfile::tempdir().unwrap();
    let account = signed_out_account(creds.path());
    let off = loopback_router(&gs, WebappBridge::new(false).with_account(account.clone()));
    let on = loopback_router(&gs, WebappBridge::new(true).with_account(account.clone()));

    let (status, error) = send(
        &off,
        Method::POST,
        "/webapp/v1/account/link",
        Some(&json!({"region": "global"})),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(error["code"], "import_not_enabled");
    assert!(!account.link_pending());

    for (body, code) in [
        (json!({}), "invalid_region"),
        (json!({"region": null}), "invalid_region"),
        (json!({"region": 1}), "invalid_region"),
        (json!({"region": "Global"}), "invalid_region"),
        (json!({"region": "us"}), "invalid_region"),
        (json!({"region": "china"}), "invalid_region"),
        (json!({"region": "global", "extra": 1}), "unknown_field"),
        (json!(["global"]), "invalid_payload"),
    ] {
        let (status, error) = send(&on, Method::POST, "/webapp/v1/account/link", Some(&body)).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(error["code"], code, "{body}");
    }
    let (status, _, error) = read(
        &on,
        Request::builder()
            .method(Method::POST)
            .uri("/webapp/v1/account/link")
            .header(header::HOST, "127.0.0.1:19765")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(r#"{"region":"global"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_payload");
    assert!(!account.link_pending());

    let started = std::time::Instant::now();
    let (status, link) = send(
        &on,
        Method::POST,
        "/webapp/v1/account/link",
        Some(&json!({"region": "cn"})),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(status, 200, "{link}");
    let b64url_43 = |v: &Value| {
        v.as_str().is_some_and(|s| {
            s.len() == 43
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
    };
    assert!(b64url_43(&link["state"]), "{link}");
    assert!(b64url_43(&link["code_challenge"]), "{link}");
    let port: u16 = link["redirect_uri"]
        .as_str()
        .and_then(|uri| uri.strip_prefix("http://127.0.0.1:"))
        .and_then(|rest| rest.strip_suffix("/callback"))
        .and_then(|port| port.parse().ok())
        .unwrap();
    assert!(port > 0);
    assert_eq!(link["expires_in"], 600);
    assert_eq!(link.as_object().unwrap().len(), 4, "{link}");

    assert!(account.link_pending());

    // The same region again: the same sign-in.
    let (_, again) = send(
        &on,
        Method::POST,
        "/webapp/v1/account/link",
        Some(&json!({"region": "cn"})),
    )
    .await;
    assert_eq!(again["state"], link["state"]);
    assert_eq!(again["redirect_uri"], link["redirect_uri"]);

    // Another website may not start one.
    let (status, _, _) = read(
        &on,
        browser(
            Method::POST,
            "/webapp/v1/account/link",
            "https://evil.example",
            r#"{"region":"global"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    account.cancel_link();
}

#[test]
fn a_link_response_never_prints_its_state() {
    let response = AccountLinkResponse {
        state: "state-secret-0123456789".to_string(),
        code_challenge: "challenge".to_string(),
        redirect_uri: "http://127.0.0.1:1/callback".to_string(),
        expires_in: 600,
    };
    let printed = format!("{response:?}");
    assert!(!printed.contains("state-secret"), "{printed}");
    assert!(printed.contains("challenge"), "{printed}");
}
