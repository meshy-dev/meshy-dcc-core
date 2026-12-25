//! `/webapp/v1/*` through the gateway's loopback extension mount: the
//! website's golden contract, the switch, origin isolation, preflight, the
//! loopback-only listener and activity reporting.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tower::ServiceExt;

use meshy_dcc_cloud::redeem::{DownloadRefusal, RedeemFailure};
use meshy_dcc_gateway::GatewayState;
use meshy_dcc_gateway::account::Region;
use meshy_dcc_gateway::account::{AccountConfig, GatewayAccount};
use meshy_dcc_gateway::build_gateway_router;
use meshy_dcc_gateway::extension::mount_loopback_extensions;
use meshy_dcc_gateway::import::testing::{
    ContractFixture, MockAnswer, MockRedeemer, Recorder, assert_golden, gateway_state, send, spawn,
    ticket,
};
use meshy_dcc_gateway::import::{
    AssetFetcher, GatewayImportHost, ImportService, InstallCommand, InstalledDccInfo,
};
use meshy_dcc_transport::discovery::types::ServiceEntry;

use super::api_tests::{BLENDER_ID, HOUDINI_A_ID, PAINTER_ID, Site, assert_error};
use super::{WEBAPP_PROTOCOL_VERSION, WebappBridge, import_enabled_from};

/// The website's samples of every `/webapp/v1` route: the contract both the
/// website and Meshy DCC test against.
const SWITCH_GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/webapp-v1-switch-contract.json"
);

/// The gateway's loopback router with `bridge` mounted.
pub(crate) fn loopback_router(gs: &GatewayState, bridge: WebappBridge) -> Router {
    mount_loopback_extensions(build_gateway_router(gs.clone()), gs, &[Arc::new(bridge)])
}

pub(crate) async fn read(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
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

pub(crate) fn browser(method: Method, uri: &str, origin: &str, body: &str) -> Request<Body> {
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
fn website_imports_are_on_by_default_unless_disabled() {
    for on in [
        None,
        Some(""),
        Some("   "),
        Some("1"),
        Some("true"),
        Some("TRUE"),
        Some("yes"),
        Some("on"),
        Some(" On "),
        Some("2"),
    ] {
        assert!(import_enabled_from(on), "{on:?}");
    }
    for off in ["0", "false", "FALSE", "no", "NO", "off", " Off "] {
        assert!(!import_enabled_from(Some(off)), "{off}");
    }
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
        ..InstalledDccInfo::default()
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

/// Every `/webapp/v1` route, recorded as the website's samples: `/status`
/// for the contract's example, an import through each of its stages and
/// endings, cancelling, the request errors, and all of it with website
/// imports off.
#[cfg_attr(
    target_os = "linux",
    ignore = "the contract names install commands, and no Linux connector is published yet"
)]
#[tokio::test]
async fn webapp_v1_matches_the_golden_contract() {
    let site = Site::start().await;
    let fx = &site.fx;
    let redeemer = &site.redeemer;
    let mut records = Vec::new();
    let example_dir = tempfile::tempdir().unwrap();
    let example = contract_example(example_dir.path(), true);
    let mut r = Recorder::new(&example, "/webapp/v1", fx);
    r.case("on/status", Method::GET, "/status", None).await;
    records.extend(r.into_records());

    redeemer.answer(
        &ticket(1),
        MockAnswer::Asset {
            url: fx.cdn_url("/bundle.zip"),
            format: "fbx".into(),
            animation: false,
        },
    );
    redeemer.answer(&ticket(3), MockAnswer::Preparing(Duration::from_secs(5)));
    redeemer.answer(
        &ticket(5),
        MockAnswer::Fail(RedeemFailure::NoCommonFormat {
            available_formats: Some(vec!["usdz".into()]),
        }),
    );
    redeemer.answer(
        &ticket(6),
        MockAnswer::Fail(RedeemFailure::DownloadNotAllowed {
            reason: DownloadRefusal::QuotaExhausted,
            retry_after_ms: None,
        }),
    );
    redeemer.answer(
        &ticket(7),
        MockAnswer::Fail(RedeemFailure::DownloadNotAllowed {
            reason: DownloadRefusal::RateLimited,
            retry_after_ms: Some(60_000),
        }),
    );
    for n in [8, 9] {
        redeemer.answer(&ticket(n), MockAnswer::Url(fx.cdn_url("/hero.glb")));
    }
    let blender = |request_id: &str, n: u32, name: &str| {
        json!({
            "request_id": request_id, "dcc_type": "blender", "instance_id": BLENDER_ID,
            "ticket": ticket(n), "name": name
        })
    };
    let job_id = |accepted: &Value| accepted["job_id"].as_str().unwrap().to_string();

    let mut r = Recorder::new(&site.app, "/webapp/v1", fx);
    let request = blender("7b1e6a40-3c1f-4c8e-a0e3-2a9d1f2b7c55", 1, "Stone Golem");
    let ok = job_id(
        &r.case("on/import", Method::POST, "/import", Some(request.clone()))
            .await,
    );
    site.ended(&ok).await;
    r.case("on/jobs/ok", Method::GET, &format!("/jobs/{ok}"), None)
        .await;
    r.case(
        "on/import/same-request-id",
        Method::POST,
        "/import",
        Some(request.clone()),
    )
    .await;
    let mut other = request.clone();
    other["ticket"] = json!(ticket(2));
    r.case(
        "on/import/request-id-conflict",
        Method::POST,
        "/import",
        Some(other),
    )
    .await;

    let (_, accepted) = site
        .import(&blender("req-preparing", 3, "Stone Golem"))
        .await;
    let preparing = job_id(&accepted);
    site.in_stage(&preparing, "preparing").await;
    r.case(
        "on/jobs/preparing",
        Method::GET,
        &format!("/jobs/{preparing}"),
        None,
    )
    .await;
    r.case(
        "on/cancel/preparing",
        Method::POST,
        &format!("/jobs/{preparing}/cancel"),
        None,
    )
    .await;

    redeemer.set_sign_in(meshy_dcc_cloud::SignIn::SignedOut);
    let (_, accepted) = site.import(&blender("req-account", 4, "Stone Golem")).await;
    let waiting = job_id(&accepted);
    site.in_stage(&waiting, "awaiting_account").await;
    r.case(
        "on/jobs/awaiting-account",
        Method::GET,
        &format!("/jobs/{waiting}"),
        None,
    )
    .await;
    r.case(
        "on/cancel/awaiting-account",
        Method::POST,
        &format!("/jobs/{waiting}/cancel"),
        Some(json!({})),
    )
    .await;
    redeemer.set_sign_in(meshy_dcc_cloud::SignIn::SignedIn {
        id: "sign-in-1".into(),
    });

    for (case, request_id, n) in [
        ("on/jobs/no-common-format", "req-formats", 5),
        (
            "on/jobs/download-not-allowed/quota-exhausted",
            "req-quota",
            6,
        ),
        ("on/jobs/download-not-allowed/rate-limited", "req-rate", 7),
    ] {
        let (_, accepted) = site.import(&blender(request_id, n, "Stone Golem")).await;
        let id = job_id(&accepted);
        site.ended(&id).await;
        r.case(case, Method::GET, &format!("/jobs/{id}"), None)
            .await;
    }
    let (_, accepted) = site
        .import(&json!({
            "request_id": "req-painter", "dcc_type": "substance3d-painter",
            "instance_id": PAINTER_ID, "ticket": ticket(8), "name": "Stone Golem"
        }))
        .await;
    let painter = job_id(&accepted);
    site.ended(&painter).await;
    r.case(
        "on/jobs/project-already-open",
        Method::GET,
        &format!("/jobs/{painter}"),
        None,
    )
    .await;

    // The mock Blender takes three seconds to import `Slow`.
    let (_, accepted) = site.import(&blender("req-slow", 9, "Slow")).await;
    let slow = job_id(&accepted);
    site.in_stage(&slow, "importing").await;
    r.case(
        "on/cancel/importing",
        Method::POST,
        &format!("/jobs/{slow}/cancel"),
        None,
    )
    .await;
    site.ended(&slow).await;
    r.case(
        "on/cancel/ended",
        Method::POST,
        &format!("/jobs/{ok}/cancel"),
        None,
    )
    .await;
    r.case(
        "on/cancel/invalid-payload",
        Method::POST,
        &format!("/jobs/{ok}/cancel"),
        Some(json!({"reason": "user"})),
    )
    .await;
    r.case(
        "on/cancel/job-not-found",
        Method::POST,
        "/jobs/job-unknown/cancel",
        None,
    )
    .await;
    r.case(
        "on/jobs/job-not-found",
        Method::GET,
        "/jobs/job-unknown",
        None,
    )
    .await;

    let launching = job_id(
        &r.case(
            "on/import/launching-host",
            Method::POST,
            "/import",
            Some(json!({
                "request_id": "req-launch", "dcc_type": "testhost",
                "ticket": ticket(10), "auto_launch_confirmed": true
            })),
        )
        .await,
    );
    site.ended(&launching).await;
    r.case(
        "on/jobs/launch-failed",
        Method::GET,
        &format!("/jobs/{launching}"),
        None,
    )
    .await;

    let with_ticket = |extra: Value| {
        let mut body = json!({"dcc_type": "blender", "ticket": ticket(11)});
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        body
    };
    for (case, body) in [
        (
            "on/import/unknown-field",
            with_ticket(json!({"format": "glb"})),
        ),
        (
            "on/import/forbidden-field",
            json!({"dcc_type": "blender", "url": "https://assets.meshy.ai/a.glb"}),
        ),
        ("on/import/missing-ticket", json!({"dcc_type": "blender"})),
        (
            "on/import/invalid-ticket",
            json!({"dcc_type": "blender", "ticket": "mdt_short"}),
        ),
        ("on/import/invalid-payload", json!("not json")),
        (
            "on/import/instance-not-found",
            with_ticket(json!({"instance_id": "deadbeef"})),
        ),
        (
            "on/import/ambiguous-instance",
            json!({"dcc_type": "houdini", "ticket": ticket(11)}),
        ),
        (
            "on/import/adapter-upgrade-required",
            json!({"dcc_type": "houdini", "instance_id": HOUDINI_A_ID, "ticket": ticket(11)}),
        ),
        (
            "on/import/host-not-running",
            json!({"dcc_type": "maya", "ticket": ticket(11)}),
        ),
        (
            "on/import/host-not-running/cannot-start",
            json!({"dcc_type": "zbrush", "ticket": ticket(11)}),
        ),
        (
            "on/import/project-host-not-running",
            json!({"dcc_type": "unity", "ticket": ticket(11)}),
        ),
        (
            "on/import/adapter-not-installed",
            json!({"dcc_type": "godot", "ticket": ticket(11)}),
        ),
    ] {
        r.case(case, Method::POST, "/import", Some(body)).await;
    }
    records.extend(r.into_records());

    // A registry of its own: the first example still holds its instances.
    let off_dir = tempfile::tempdir().unwrap();
    let example = contract_example(off_dir.path(), false);
    let mut r = Recorder::new(&example, "/webapp/v1", fx);
    r.case("off/status", Method::GET, "/status", None).await;
    records.extend(r.into_records());
    let off = site.app(false);
    let mut r = Recorder::new(&off, "/webapp/v1", fx);
    r.case(
        "off/import",
        Method::POST,
        "/import",
        Some(blender("req-off", 12, "Stone Golem")),
    )
    .await;
    r.case("off/jobs", Method::GET, &format!("/jobs/{ok}"), None)
        .await;
    r.case(
        "off/cancel",
        Method::POST,
        &format!("/jobs/{ok}/cancel"),
        None,
    )
    .await;
    records.extend(r.into_records());

    // Every error sample has the contract's status, `retryable` and
    // `legacy_fallback`.
    for record in &records {
        let response = &record["response"];
        if record["status"].as_u64().unwrap() >= 400 {
            assert_error(
                u16::try_from(record["status"].as_u64().unwrap()).unwrap(),
                response,
                response["code"].as_str().unwrap(),
            );
        }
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
        (Method::POST, "/webapp/v1/import"),
        (Method::GET, "/webapp/v1/jobs/job-1"),
        (Method::POST, "/webapp/v1/jobs/job-1/cancel"),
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

    // ... and its answer with CORS and Private Network Access headers on
    // `/webapp/v1`.
    for (uri, expected) in [
        ("/webapp/v1/status", StatusCode::OK),
        ("/webapp/v1/jobs/job-unknown", StatusCode::NOT_FOUND),
    ] {
        let (status, headers, body) =
            read(&app, browser(Method::GET, uri, "https://www.meshy.ai", "")).await;
        assert_eq!(status, expected, "{uri}: {body}");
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
        if uri.ends_with("/status") {
            assert_eq!(body["protocol_version"], WEBAPP_PROTOCOL_VERSION);
        } else {
            assert_error(status.as_u16(), &body, "job_not_found");
        }
    }
    assert_eq!(WEBAPP_PROTOCOL_VERSION, 3);

    // Any other origin gets 403 everywhere and no CORS header.
    for (method, uri) in [
        (Method::POST, "/v1/call"),
        (Method::POST, "/mcp"),
        (Method::GET, "/webapp/v1/status"),
        (Method::GET, "/webapp/v1/jobs/job-1"),
        (Method::POST, "/webapp/v1/jobs/job-1/cancel"),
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
            assert_error(status.as_u16(), &body, "origin_not_allowed");
        }
    }

    // DNS rebinding: a non-loopback Host is refused even with the website's origin.
    let rebind = Request::builder()
        .uri("/webapp/v1/status")
        .header(header::HOST, "rebind.evil.example:19765")
        .header(header::ORIGIN, "https://www.meshy.ai")
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = read(&app, rebind).await;
    assert_error(status.as_u16(), &body, "host_not_allowed");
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
pub(crate) async fn settled(app: &Router, job_id: &str) -> Value {
    for _ in 0..250 {
        let (_, job) = send(app, Method::GET, &format!("/webapp/v1/jobs/{job_id}"), None).await;
        if job["status"] != "running" {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("job {job_id} did not settle");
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
        Some(&json!({"dcc_type": "blender", "ticket": ticket(2)})),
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
pub(crate) fn signed_out_account(dir: &std::path::Path) -> GatewayAccount {
    GatewayAccount::new(AccountConfig {
        token_store_dir: Some(dir.to_path_buf()),
        disable_env_api_key: true,
        ..AccountConfig::default()
    })
}

const USER: &str = "3f2c9d0e-8a7b-4c1d-9e2f-3a4b5c6d7e8f";

/// A refused renewal and a declined sign-in both leave the account
/// unconnected.
#[tokio::test]
async fn a_refused_renewal_and_a_declined_sign_in_leave_the_account_unconnected() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let creds = tempfile::tempdir().unwrap();
    let account = signed_out_account(creds.path());
    let app = loopback_router(&gs, WebappBridge::new(true).with_account(account.clone()));

    let marker = meshy_dcc_cloud::ReauthMarker {
        reauth_required: true,
        region: Region::Global,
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
    let link = account.start_link(Region::Global).await.unwrap();
    let address = link
        .params
        .redirect_uri
        .strip_prefix("http://")
        .and_then(|rest| rest.strip_suffix("/callback"))
        .unwrap()
        .to_string();
    let query = format!(
        "error=access_denied&state={}&iss=https%3A%2F%2Fapi.meshy.ai",
        link.params.state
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
/// the job waits for one. A download URL is refused in every environment.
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
    for url_body in [
        json!({"dcc_type": "blender", "url": fx.cdn_url("/hero.glb")}),
        json!({"dcc_type": "blender", "url": fx.cdn_url("/hero.glb"), "format": "glb"}),
        json!({"dcc_type": "blender", "url": fx.cdn_url("/hero.glb"), "ticket": ticket(3)}),
    ] {
        let (status, error) = send(&app, Method::POST, "/webapp/v1/import", Some(&url_body)).await;
        assert_error(status, &error, "forbidden_field");
    }
    assert!(!service.is_busy());

    redeemer.set_sign_in(meshy_dcc_cloud::SignIn::SignedOut);
    let ticket_body = json!({"dcc_type": "blender", "ticket": ticket(3)});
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
}

/// A website import without a ticket is missing its ticket.
#[tokio::test]
async fn a_website_import_without_a_source_misses_its_ticket() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let fx = ContractFixture::start(&gs).await;
    let service = fx
        .import_service(&gs)
        .with_ticket_redeemer(MockRedeemer::signed_in());
    let app = loopback_router(
        &gs,
        WebappBridge::new(true).with_import_service(service.clone()),
    );
    for body in [
        json!({"dcc_type": "blender"}),
        json!({"dcc_type": "blender", "ticket": null}),
        json!({"dcc_type": "blender", "name": "Hero", "request_id": "req-1"}),
    ] {
        let (status, error) = send(&app, Method::POST, "/webapp/v1/import", Some(&body)).await;
        assert_error(status, &error, "missing_ticket");
    }
}

/// The website sends no `format`: a ticket's format is the one Meshy picks
/// from the connector's when the job redeems it. A `format` is refused.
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
    for format in ["obj", "glb", "fbx"] {
        let body = json!({"dcc_type": "blender", "ticket": ticket(19), "format": format});
        let (status, error) = send(&app, Method::POST, "/webapp/v1/import", Some(&body)).await;
        assert_error(status, &error, "unknown_field");
    }
    for n in 20..23 {
        let t = ticket(n);
        redeemer.answer(
            &t,
            MockAnswer::Asset {
                url: fx.cdn_url("/bundle.zip"),
                format: "fbx".into(),
                animation: false,
            },
        );
        let body = json!({"dcc_type": "blender", "ticket": t});
        let (status, accepted) = send(&app, Method::POST, "/webapp/v1/import", Some(&body)).await;
        assert_eq!(status, 202, "{accepted}");
        let job = settled(&app, accepted["job_id"].as_str().unwrap()).await;
        assert_eq!(job["status"], "ok", "{job}");
        assert_eq!(job["format"], "fbx");
    }
    assert_eq!(
        redeemer.formats_sent(),
        vec![vec!["glb".to_string(), "fbx".to_string()]; 3]
    );
}

/// Browser guard hardening on `/webapp/v1/*`:
/// - Arbitrary loopback ports (e.g. `http://localhost:3000`) are refused with
///   `403 origin_not_allowed` and no CORS headers.
/// - Same-port gateway own page (`http://127.0.0.1:19765`, `http://localhost:19765`)
///   is accepted.
/// - Missing `Origin` with `Sec-Fetch-Site: cross-site`, `same-site`, empty, or
///   unknown is refused with `403 origin_not_allowed` and no CORS headers;
///   `same-origin` and `none` pass.
/// - Non-exact loopback `Host` values (LAN IPs, `127.0.0.2`, `app.localhost`,
///   missing port) are refused with `403 host_not_allowed` and no CORS headers.
/// - Non-browser requests (no `Origin`, no `Sec-Fetch-Site`) continue working.
#[tokio::test]
async fn webapp_v1_hardens_loopback_ports_fetch_site_and_exact_hosts() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let app = loopback_router(&gs, WebappBridge::new(true));

    let assert_no_cors = |headers: &HeaderMap, ctx: &str| {
        assert!(
            headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "{ctx}: unexpected ACAO"
        );
        assert!(
            headers
                .get("access-control-allow-private-network")
                .is_none(),
            "{ctx}: unexpected ACAPN"
        );
    };

    // Different loopback ports -> 403 origin_not_allowed, no CORS headers.
    for origin in [
        "http://localhost:3000",
        "http://127.0.0.1:5173",
        "http://[::1]:3000",
        "http://localhost",
        "http://127.0.0.1",
    ] {
        for (method, uri, body) in [
            (Method::GET, "/webapp/v1/status", ""),
            (Method::POST, "/webapp/v1/import", "{}"),
            (Method::OPTIONS, "/webapp/v1/import", ""),
        ] {
            let (status, headers, resp_body) =
                read(&app, browser(method.clone(), uri, origin, body)).await;
            assert_error(status.as_u16(), &resp_body, "origin_not_allowed");
            assert_no_cors(&headers, &format!("{origin} {method} {uri}"));
        }
    }

    // Gateway's own page on the matching Host port is accepted.
    for (host, origin) in [
        ("127.0.0.1:19765", "http://127.0.0.1:19765"),
        ("127.0.0.1:19765", "http://localhost:19765"),
        ("localhost:19765", "http://localhost:19765"),
        ("localhost:19765", "http://127.0.0.1:19765"),
        ("[::1]:19765", "http://[::1]:19765"),
    ] {
        let req = Request::builder()
            .method(Method::GET)
            .uri("/webapp/v1/status")
            .header(header::HOST, host)
            .header(header::ORIGIN, origin)
            .body(Body::empty())
            .unwrap();
        let (status, headers, _) = read(&app, req).await;
        assert_eq!(status, StatusCode::OK, "{host} / {origin}");
        assert_eq!(
            headers
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some(origin)
        );
    }

    // Missing Origin + Sec-Fetch-Site: cross-site / same-site / empty / unknown -> 403, no CORS.
    for site in ["cross-site", "same-site", "", "unknown"] {
        for (method, uri) in [
            (Method::GET, "/webapp/v1/status"),
            (Method::POST, "/webapp/v1/import"),
            (Method::OPTIONS, "/webapp/v1/import"),
        ] {
            let req = Request::builder()
                .method(method.clone())
                .uri(uri)
                .header(header::HOST, "127.0.0.1:19765")
                .header("sec-fetch-site", site)
                .body(Body::empty())
                .unwrap();
            let (status, headers, resp_body) = read(&app, req).await;
            assert_error(status.as_u16(), &resp_body, "origin_not_allowed");
            assert_no_cors(&headers, &format!("site={site:?} {method} {uri}"));
        }
    }

    // Missing Origin + Sec-Fetch-Site: same-origin or none -> 200.
    for site in ["same-origin", "none"] {
        let req = Request::builder()
            .method(Method::GET)
            .uri("/webapp/v1/status")
            .header(header::HOST, "127.0.0.1:19765")
            .header("sec-fetch-site", site)
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = read(&app, req).await;
        assert_eq!(status, StatusCode::OK, "site={site}");
    }

    // Browser Host check requires exact loopback authority (non-loopback IPs,
    // other loopback names, and missing/invalid ports are refused with no CORS).
    for bad_host in [
        "192.168.1.20:19765",
        "10.0.0.5:19765",
        "127.0.0.2:19765",
        "app.localhost:19765",
        "127.0.0.1",
        "localhost:019765",
        "127.0.0.1:0",
    ] {
        let req = Request::builder()
            .method(Method::GET)
            .uri("/webapp/v1/status")
            .header(header::HOST, bad_host)
            .header(header::ORIGIN, "https://www.meshy.ai")
            .body(Body::empty())
            .unwrap();
        let (status, headers, resp_body) = read(&app, req).await;
        assert_error(status.as_u16(), &resp_body, "host_not_allowed");
        assert_no_cors(&headers, bad_host);
    }

    // Non-browser client (no Origin, no Sec-Fetch-Site) continues to work.
    let cli_req = Request::builder()
        .method(Method::GET)
        .uri("/webapp/v1/status")
        .header(header::HOST, "127.0.0.1:19765")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = read(&app, cli_req).await;
    assert_eq!(status, StatusCode::OK);
}

#[test]
fn import_usage_omits_custom_build_labels() {
    let mut counts = meshy_dcc_gateway::telemetry::Counters::default();
    for version in ["1.2.3+artist", "1.2.3-private"] {
        counts
            .counts
            .insert(format!("import|webapp|blender|ok||||{version}|0"), 1);
    }
    let rows = crate::usage::rows(&counts);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1["count"], 2);
    assert!(rows[0].1["adapter_version"].is_null());
}

#[test]
fn import_usage_is_bounded_and_excludes_untrusted_text() {
    let mut counts = meshy_dcc_gateway::telemetry::Counters::default();
    for n in 1..=215 {
        counts.counts.insert(
            format!(
                "import|webapp|blender|error|downloading|download_failed|cdn_http:503|1.0.{n}|1"
            ),
            2,
        );
    }
    for secret in [
        "/Users/artist/scene.blend",
        "private_project",
        "mdt_private_ticket",
        "private_token",
        "artist",
    ] {
        counts.counts.insert(
            format!("import|link|{secret}|error|submit|{secret}|svc:{secret}|{secret}|1"),
            20,
        );
        counts.counts.insert(
            format!("import|webapp|blender|error|importing|import_failed|adapter:{secret}|1.2.3|0"),
            20,
        );
    }
    let mut rows = crate::usage::rows(&counts);
    assert_eq!(rows.len(), 201);
    let (_, marker) = rows.pop().unwrap();
    assert_eq!(marker["truncated"], true);
    assert_eq!(marker["dropped_count"], 30);
    assert_eq!(marker["dropped_groups"], 15);
    assert_eq!(marker["totals"]["webapp"]["terminal"]["error"], 430);
    for (name, row) in rows {
        assert_eq!(name, "meshy_dcc_webapp_imports");
        assert_eq!(row["count"], 2);
        assert_eq!(row["p95"], "100-500ms");
        assert_eq!(row["raw_error"], "cdn_http:503");
        assert!(!row.to_string().contains("private"));
        assert!(!row.to_string().contains("artist"));
    }
}

const MAYA_ID: &str = "44440000-0000-4000-8000-000000000001";

#[tokio::test]
async fn import_usage_counts_finished_jobs_without_polling() {
    const CASE: &str = "tests::import_usage_counts_finished_jobs_without_polling";
    if std::env::var("MESHY_DCC_USAGE_TEST").as_deref() != Ok(CASE) {
        let root = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", CASE, "--nocapture"])
            .env("MESHY_DCC_USAGE_TEST", CASE)
            .env("MESHY_DCC_SETTINGS_FILE", root.path().join("settings.json"))
            .env("MESHY_DCC_TELEMETRY_HOST", "http://127.0.0.1:9")
            .env("MESHY_DCC_TELEMETRY", "1")
            .env_remove("DO_NOT_TRACK");
        for key in meshy_dcc_gateway::telemetry::CI_VARS {
            child.env_remove(key);
        }
        let out = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{stdout} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    crate::register();
    let site = Site::start().await;
    // Both carry animations whose names the user chose; the connector of the
    // second would lose one.
    site.fx.register_host(&site.gs, "maya", MAYA_ID, None);
    for i in [1, 4] {
        site.redeemer.answer(
            &ticket(i),
            MockAnswer::Skinned {
                url: site.fx.cdn_url("/hero.glb"),
                format: "glb".into(),
                animations: vec!["private_dance".into(), "artist jump".into()],
            },
        );
    }
    site.redeemer
        .answer(&ticket(2), MockAnswer::Fail(RedeemFailure::TicketExpired));
    for (i, dcc) in [(1, "blender"), (2, "blender"), (4, "maya")] {
        let body = json!({"dcc_type":dcc,"ticket":ticket(i),"request_id":format!("private-request-{i}"),"name":"private_scene"});
        let (first, retry) = tokio::join!(site.import(&body), site.import(&body));
        assert_eq!((first.0, retry.0), (202, 202));
        assert_eq!(first.1["job_id"], retry.1["job_id"]);
        if i == 1 {
            site.job(first.1["job_id"].as_str().unwrap()).await;
        }
    }
    let denied = browser(
        Method::OPTIONS,
        "/webapp/v1/import",
        "https://invalid.example",
        "{}",
    );
    assert_eq!(read(&site.app, denied).await.0, StatusCode::FORBIDDEN);
    for (host, origin) in [
        ("invalid.example", "https://meshy.ai"),
        ("127.0.0.1:19765", "https://invalid.example"),
    ] {
        let mut req = browser(Method::POST, "/webapp/v1/import", origin, "{}");
        req.headers_mut()
            .insert(header::HOST, host.parse().unwrap());
        assert_eq!(read(&site.app, req).await.0, StatusCode::FORBIDDEN);
    }
    let mut large = browser(Method::POST, "/webapp/v1/import", "https://meshy.ai", "{}");
    large
        .headers_mut()
        .insert(header::CONTENT_LENGTH, "2000000".parse().unwrap());
    assert_eq!(
        read(&site.app, large).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // An earlier arrival and today's replay must still produce just one
    // receipt. The job itself finishes on the current day.
    site.redeemer
        .answer(&ticket(3), MockAnswer::Fail(RedeemFailure::TicketExpired));
    let prior = json!({"dcc_type":"blender","ticket":ticket(3),"request_id":"prior-day"});
    let before_midnight = std::time::UNIX_EPOCH + Duration::from_secs(20_001 * 86_400 - 1);
    site.service
        .clone()
        .expecting_tickets()
        .with_observer(crate::usage::website)
        .submit_at(&prior, crate::WEBAPP_MOUNT_PREFIX, before_midnight)
        .await
        .unwrap();
    assert_eq!(site.import(&prior).await.0, 202);
    let end = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let counts = meshy_dcc_gateway::telemetry::read_counters(false);
        let rows = crate::usage::rows(&counts);
        if rows.iter().any(|(_, r)| r["outcome"] == "ok")
            && rows
                .iter()
                .any(|(_, r)| r["outcome"] == "error" && r["dcc_type"] == "maya")
            && rows
                .iter()
                .filter(|(_, r)| r["fail_reason"] == "ticket_expired")
                .map(|(_, r)| r["count"].as_u64().unwrap())
                .sum::<u64>()
                >= 2
        {
            let total = |phase: &str, outcome: &str| {
                rows.iter()
                    .filter(|(_, r)| r["phase"] == phase && r["outcome"] == outcome)
                    .map(|(_, r)| r["count"].as_u64().unwrap())
                    .sum::<u64>()
            };
            assert_eq!(total("received", "accepted"), 4);
            let previous = rows
                .iter()
                .filter(|(_, r)| r["activity_day"] == "2024-10-04")
                .collect::<Vec<_>>();
            assert_eq!(previous.len(), 1);
            assert_eq!(previous[0].1["outcome"], "accepted");
            assert_eq!(previous[0].1["count"], 1);
            assert_eq!(total("received", "rejected"), 3);
            assert_eq!(total("terminal", "ok"), 1);
            assert_eq!(total("terminal", "error"), 3);
            assert!(
                rows.iter()
                    .all(|(_, r)| r["activity_day"].as_str().unwrap().len() == 10)
            );
            assert!(
                rows.iter()
                    .any(|(_, r)| r["outcome"] == "ok" && r["dcc_type"] == "blender")
            );
            for code in [
                "ticket_expired",
                "multiple_animations_not_supported",
                "host_not_allowed",
                "origin_not_allowed",
                "payload_too_large",
            ] {
                assert!(
                    rows.iter().any(|(_, r)| r["fail_reason"] == code),
                    "{rows:?}"
                );
            }
            let forbidden = [
                "private", "mdt_", BLENDER_ID, "hero.glb", "artist", "userID",
            ];
            for secret in forbidden {
                assert!(!format!("{counts:?}").contains(secret));
            }
            let mut input = meshy_dcc_gateway::telemetry::RollupInput {
                counters: counts,
                ..Default::default()
            };
            input.counters.counts.insert(
                "import|link|artist|error|private_scene|mdt_private_ticket|private_token|/private-project|0".into(), 1,
            );
            let events = meshy_dcc_gateway::telemetry::assert_private_rollup(&input, &forbidden);
            let imports = events
                .iter()
                .filter(|e| e["eventName"] == "meshy_dcc_webapp_imports")
                .collect::<Vec<_>>();
            assert_eq!(
                imports
                    .iter()
                    .map(|e| e["value"].as_u64().unwrap())
                    .sum::<u64>(),
                11
            );
            for event in imports {
                assert_eq!(event["metadata"]["event_value"], event["value"].to_string());
                assert_eq!(event["metadata"]["source"], "webapp");
            }
            break;
        }
        assert!(tokio::time::Instant::now() < end, "{rows:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
