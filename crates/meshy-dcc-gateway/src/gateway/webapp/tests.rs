//! End-to-end and unit tests for `/webapp/v1/*`, origin isolation,
//! `AssetFetcher`, async import + conflict resolution, pluggable legacy bridge,
//! and runtime `gateway.json` discovery.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Redirect;
use axum::routing::{get, post};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{RwLock, broadcast, watch};
use tower::ServiceExt;

use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::ServiceEntry;

#[cfg(feature = "admin")]
use crate::gateway::router::build_gateway_router_with_admin;
use crate::gateway::router::{build_gateway_router, build_gateway_router_with_webapp};
use crate::gateway::state::GatewayState;

use super::WebappState;
use super::asset_fetcher::{AssetFetchError, AssetFetcher, extract_zip_safely};
use super::core_adapter::CoreAdapterExecutor;
use super::discovery_file::{
    GatewayDiscoveryFileGuard, GatewayDiscoveryRecord, gateway_discovery_path_with,
    read_discovery_record,
};
use super::jobs::WebappJobStore;
use super::legacy_bridge::{LegacyBridgeExecutor, LegacyPluginSlot};
use super::traits::TargetSource;
use super::types::{InstalledDccInfo, TargetTransport};

pub(super) fn make_gateway_state(registry_dir: &std::path::Path) -> GatewayState {
    let registry = Arc::new(FileRegistry::new(registry_dir).unwrap());
    let (yield_tx, _) = watch::channel(false);
    let (events_tx, _) = broadcast::channel::<String>(8);
    GatewayState {
        import_activity: Default::default(),
        ingress: Arc::new(crate::gateway::http_limits::GatewayIngressState::from_env()),
        resilience: Arc::new(Default::default()),
        registry,
        http_instance_registry: Arc::new(parking_lot::RwLock::new(
            crate::gateway::http_registration::HttpInstanceRegistry::default(),
        )),
        mdns_instance_registry: Arc::new(parking_lot::RwLock::new(
            crate::gateway::mdns_registration::MdnsInstanceRegistry::default(),
        )),
        relay_instance_registry: Arc::new(parking_lot::RwLock::new(
            crate::gateway::relay_registration::RelayInstanceRegistry::default(),
        )),
        stale_timeout: Duration::from_secs(30),
        backend_timeout: Duration::from_secs(10),
        async_dispatch_timeout: Duration::from_secs(60),
        wait_terminal_timeout: Duration::from_secs(600),
        server_name: "meshy-dcc-gateway".into(),
        server_version: "0.2.4".into(),
        own_host: "127.0.0.1".into(),
        own_port: 19765,
        http_client: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        yield_tx: Arc::new(yield_tx),
        events_tx: Arc::new(events_tx),
        protocol_version: Arc::new(RwLock::new(None)),
        resource_subscriptions: Arc::new(RwLock::new(HashMap::new())),
        client_attribution: Arc::new(
            crate::gateway::caller_attribution::ClientAttributionStore::default(),
        ),
        pending_calls: Arc::new(RwLock::new(HashMap::new())),
        subscriber: crate::gateway::sse_subscriber::SubscriberManager::default(),
        allow_unknown_tools: false,
        policy: Arc::new(crate::gateway::GatewayPolicy::default()),
        adapter_version: None,
        adapter_dcc: Some("gateway".into()),
        capability_index: Arc::new(crate::gateway::capability::CapabilityIndex::new()),
        search_cache: Arc::new(crate::gateway::capability::search_cache::SearchCache::new(
            Default::default(),
        )),
        event_log: Arc::new(crate::gateway::event_log::EventLog::new()),
        #[cfg(feature = "prometheus")]
        gateway_metrics: Arc::new(crate::gateway::event_log::GatewayMetrics::new()),
        middleware_chain: Arc::new(crate::gateway::middleware::MiddlewareChain::new()),
        instance_diagnostics: Arc::new(
            crate::gateway::instance_diagnostics::InstanceDiagnosticsStore::new(),
        ),
        traffic_capture: Arc::new(crate::gateway::traffic::TrafficCapture::disabled()),
        search_telemetry: Arc::new(crate::gateway::search_telemetry::SearchTelemetryStore::new()),
        debug_routes_enabled: false,
        auth: Arc::new(crate::gateway::security::GatewayAuth::disabled()),
        update_manifest_url: None,
        gateway_persist: true,
        gateway_idle_timeout_secs: 30,
        semantic_search_enabled: false,
        #[cfg(feature = "admin-persist-sqlite")]
        admin_sqlite_lane: None,
    }
}

async fn read_json(resp: axum::response::Response) -> (StatusCode, axum::http::HeaderMap, Value) {
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, headers, value)
}

async fn spawn_axum(router: Router) -> (u16, tokio::sync::oneshot::Sender<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });
    (port, tx)
}

// ── 0. Website imports are off unless turned on ──────────────────────────────

#[tokio::test]
async fn gateway_activity_protects_unfinished_website_import_jobs() {
    use std::time::Instant;

    use super::jobs::JobRecord;
    use super::types::{JobStatus, ValidatedImportRequest};
    use crate::gateway::lifecycle::assert_activity_parity;

    let dir = tempfile::tempdir().unwrap();
    let gw = make_gateway_state(dir.path());
    let mut webapp = WebappState::from_gateway(gw.clone());
    let jobs = webapp.jobs.clone();
    webapp.import_enabled = false;
    let disabled = build_gateway_router_with_webapp(gw.clone(), webapp.clone());
    webapp.import_enabled = true;
    let app = build_gateway_router_with_webapp(gw, webapp);
    assert_eq!(assert_activity_parity(&app, false).await["state"], "idle");
    jobs.insert(JobRecord {
        job_id: "job-fixture".into(),
        request_id: "request-fixture".into(),
        status: JobStatus::Running,
        stage: Some("launching_host".into()),
        code: None,
        message: None,
        details: None,
        readback: None,
        instance_id: None,
        duration_ms: None,
        retryable: None,
        created_at: Instant::now(),
        target: None,
        request: ValidatedImportRequest {
            request_id: "request-fixture".into(),
            dcc_type: "blender".into(),
            instance_id: None,
            url: "https://assets.meshy.ai/models/1/crate.glb".into(),
            format: "glb".into(),
            name: None,
            animation: None,
            frame_rate: None,
            sim_ready: None,
            conflict_policy: Default::default(),
            auto_launch_confirmed: true,
        },
        staged_asset: None,
    });
    assert_eq!(
        assert_activity_parity(&disabled, false).await["state"],
        "idle"
    );
    assert_eq!(assert_activity_parity(&app, false).await["state"], "busy");
    assert_eq!(assert_activity_parity(&app, true).await["state"], "idle");
    for (status, expected) in [
        (JobStatus::NeedsAction, "busy"),
        (JobStatus::Ok, "idle"),
        (JobStatus::Error, "idle"),
    ] {
        jobs.update("job-fixture", |job| job.status = status)
            .unwrap();
        assert_eq!(assert_activity_parity(&app, false).await["state"], expected);
    }
}

#[tokio::test]
async fn website_imports_answer_not_enabled_while_off() {
    let dir = tempfile::tempdir().unwrap();
    let gw = make_gateway_state(dir.path());
    let mut webapp = WebappState::from_gateway(gw.clone());
    webapp.import_enabled = false;
    let app = build_gateway_router_with_webapp(gw, webapp);
    let call = |method: Method, uri: &str, body: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:19765")
            .header(header::ORIGIN, "https://www.meshy.ai")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    let import = r#"{"dcc_type":"blender","format":"glb","url":"https://assets.meshy.ai/models/1/crate.glb"}"#;
    for (uri, body) in [
        ("/webapp/v1/import", import),
        (
            "/webapp/v1/jobs/job-1/resolve",
            r#"{"conflict_policy":"import_resource"}"#,
        ),
    ] {
        let resp = app
            .clone()
            .oneshot(call(Method::POST, uri, body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{uri}");
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(body["code"], "import_not_enabled", "{uri}");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("MESHY_DCC_WEBAPP_IMPORT"),
            "{uri}"
        );
    }

    // The website can tell before it tries.
    let resp = app
        .oneshot(call(Method::GET, "/webapp/v1/status", ""))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(body["import_enabled"], false);
}

// ── 1. Origin isolation & CORS preflight ─────────────────────────────────────

#[tokio::test]
async fn webapp_routes_answer_only_on_the_loopback_listener() {
    let dir = tempfile::tempdir().unwrap();
    let local = build_gateway_router(make_gateway_state(dir.path()));
    let remote = crate::gateway::router::without_webapp_routes(local.clone());
    let request = |method: Method, uri: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "192.168.1.50:29765")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(if uri.ends_with("/import") { "{}" } else { "" }))
            .unwrap()
    };

    let resp = local
        .clone()
        .oneshot(request(Method::GET, "/webapp/v1/status"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    for (method, uri) in [
        (Method::GET, "/webapp/v1/status"),
        (Method::GET, "/webapp/v1/targets"),
        (Method::POST, "/webapp/v1/import"),
        (Method::GET, "/webapp/v1/jobs/job-1"),
        (Method::POST, "/webapp/v1/jobs/job-1/resolve"),
        (Method::OPTIONS, "/webapp/v1/import"),
    ] {
        let resp = remote
            .clone()
            .oneshot(request(method.clone(), uri))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} {uri}");
    }
    let resp = remote
        .oneshot(request(Method::GET, "/health"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn origin_isolation_blocks_meshy_origin_on_core_routes_and_allows_webapp_routes() {
    let dir = tempfile::tempdir().unwrap();
    let gs = make_gateway_state(dir.path());
    let app = build_gateway_router(gs);

    // `Origin: https://www.meshy.ai` MUST get 403 on `/v1/call` and `/mcp`.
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
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:19765")
            .header(header::ORIGIN, "https://www.meshy.ai")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected 403 for Origin https://www.meshy.ai on {uri}"
        );
    }

    // `Origin: https://www.meshy.ai` gets 200 on `/webapp/v1/status` and `/webapp/v1/targets`.
    for uri in ["/webapp/v1/status", "/webapp/v1/targets"] {
        let req = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:19765")
            .header(header::ORIGIN, "https://www.meshy.ai")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = read_json(app.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "expected 200 on {uri}: {body}");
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
        assert_eq!(body["protocol_version"], 1);
    }

    // `Origin: https://evil.example` MUST get 403 everywhere.
    for (method, uri) in [
        (Method::POST, "/v1/call"),
        (Method::POST, "/mcp"),
        (Method::GET, "/webapp/v1/status"),
        (Method::GET, "/webapp/v1/targets"),
        (Method::OPTIONS, "/webapp/v1/import"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:19765")
            .header(header::ORIGIN, "https://evil.example")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected 403 for evil origin on {uri}"
        );
        assert!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none(),
            "evil origin must never receive ACAO header on {uri}"
        );
    }

    // Anti-DNS-rebinding: non-loopback Host header MUST get 403 even with valid Meshy Origin.
    let rebind_req = Request::builder()
        .method(Method::GET)
        .uri("/webapp/v1/status")
        .header(header::HOST, "rebind.evil.example:19765")
        .header(header::ORIGIN, "https://www.meshy.ai")
        .body(Body::empty())
        .unwrap();
    let rebind_resp = app.clone().oneshot(rebind_req).await.unwrap();
    assert_eq!(rebind_resp.status(), StatusCode::FORBIDDEN);
}

#[cfg(feature = "admin")]
#[tokio::test]
async fn origin_isolation_blocks_meshy_origin_on_admin_health_and_allows_webapp() {
    let dir = tempfile::tempdir().unwrap();
    let gs = make_gateway_state(dir.path());
    let admin_state = crate::gateway::admin::state::AdminState::new(gs.clone());
    let app = build_gateway_router_with_admin(gs, Some(admin_state), "/admin");

    let admin_req = Request::builder()
        .method(Method::GET)
        .uri("/admin/api/health")
        .header(header::HOST, "127.0.0.1:19765")
        .header(header::ORIGIN, "https://www.meshy.ai")
        .body(Body::empty())
        .unwrap();
    let admin_resp = app.clone().oneshot(admin_req).await.unwrap();
    assert_eq!(admin_resp.status(), StatusCode::FORBIDDEN);

    let webapp_req = Request::builder()
        .method(Method::GET)
        .uri("/webapp/v1/status")
        .header(header::HOST, "127.0.0.1:19765")
        .header(header::ORIGIN, "https://www.meshy.ai")
        .body(Body::empty())
        .unwrap();
    let webapp_resp = app.clone().oneshot(webapp_req).await.unwrap();
    assert_eq!(webapp_resp.status(), StatusCode::OK);
}

// ── 2. OPTIONS preflight with Private Network Access ─────────────────────────

#[tokio::test]
async fn options_preflight_on_webapp_import_returns_cors_and_pna_headers() {
    let dir = tempfile::tempdir().unwrap();
    let gs = make_gateway_state(dir.path());
    let app = build_gateway_router(gs);

    let req = Request::builder()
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

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        resp.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("https://www.meshy.ai")
    );
    assert_eq!(
        resp.headers()
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .and_then(|v| v.to_str().ok()),
        Some("GET, POST, OPTIONS")
    );
    assert_eq!(
        resp.headers()
            .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .and_then(|v| v.to_str().ok()),
        Some("Content-Type, Accept, X-Meshy-Request-Id")
    );
    assert_eq!(
        resp.headers()
            .get("access-control-allow-private-network")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
}

// ── 3. AssetFetcher security & streaming verification ────────────────────────

#[tokio::test]
async fn asset_fetcher_rejects_disallowed_urls_ssrf_redirects_oversized_and_zip_slip() {
    let prod_fetcher = AssetFetcher::new();

    // Non-allowlisted hosts, http://, local paths, userinfo must be rejected.
    for bad_url in [
        "http://assets.meshy.ai/model.glb",
        "https://evil.example/model.glb",
        "https://assets.meshy.ai.evil.example/model.glb",
        "https://127.0.0.1/model.glb",
        "https://169.254.169.254/latest/meta-data/",
        "https://user:pass@assets.meshy.ai/model.glb",
        "file:///etc/passwd",
        "/etc/passwd",
        "C:\\Windows\\System32\\cmd.exe",
    ] {
        assert!(
            prod_fetcher.validate_url(bad_url).is_err(),
            "expected prod AssetFetcher to reject {bad_url}"
        );
    }

    // Valid Meshy CDN URLs are accepted by URL validation.
    for good_url in [
        "https://assets.meshy.ai/task/model.glb?Expires=9999",
        "https://cdn.meshy.ai/models/hero.fbx",
        "https://assets.meshy.cn/models/hero.glb",
        "https://cdn.meshy.cn/models/hero.zip",
    ] {
        assert!(
            prod_fetcher.validate_url(good_url).is_ok(),
            "expected prod AssetFetcher to accept {good_url}"
        );
    }

    // Mock CDN server on port A + forbidden internal target on port B.
    let secret_hits = Arc::new(AtomicUsize::new(0));
    let secret_hits_clone = secret_hits.clone();
    let (forbidden_port, _stop_forbidden) = spawn_axum(Router::new().route(
        "/secret",
        get(move || {
            let hits = secret_hits_clone.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                "secret-metadata"
            }
        }),
    ))
    .await;

    let payload_bytes = b"glTF\x02\x00\x00\x00mock-glb-binary-payload".to_vec();
    let expected_hash = {
        let mut h = Sha256::new();
        h.update(&payload_bytes);
        h.finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let payload_for_route = payload_bytes.clone();
    let oversized_payload = vec![b'X'; 4096];

    let (cdn_port, _stop_cdn) = spawn_axum(
        Router::new()
            .route(
                "/good.glb",
                get(move |headers: axum::http::HeaderMap| {
                    let data = payload_for_route.clone();
                    async move {
                        assert!(
                            headers.get(header::AUTHORIZATION).is_none(),
                            "AssetFetcher must never send Authorization header"
                        );
                        assert!(
                            headers.get(header::COOKIE).is_none(),
                            "AssetFetcher must never send Cookie header"
                        );
                        data
                    }
                }),
            )
            .route(
                "/oversized.glb",
                get(move || {
                    let data = oversized_payload.clone();
                    async move { data }
                }),
            )
            .route(
                "/ssrf-redirect",
                get(move || async move {
                    Redirect::temporary(&format!("http://127.0.0.1:{forbidden_port}/secret"))
                }),
            )
            .route(
                "/evil-host-redirect",
                get(|| async { Redirect::temporary("https://evil.example/payload.glb") }),
            ),
    )
    .await;

    let staging = tempfile::tempdir().unwrap();
    // Allow ONLY `127.0.0.1` on `cdn_port`, with a 1024-byte cap so `/oversized.glb` trips the cap.
    let fetcher = AssetFetcher::for_loopback_test(
        vec!["127.0.0.1".to_string()],
        Some(vec![cdn_port]),
        staging.path().to_path_buf(),
        1024,
        2048,
    );

    // Valid download streams, verifies SHA-256, and writes handoff-receipt.json.
    let staged = fetcher
        .fetch_and_stage(
            &format!("http://127.0.0.1:{cdn_port}/good.glb"),
            "req-hash-test",
            "glb",
            Some("hero_mesh"),
            None,
        )
        .await
        .expect("valid asset download should succeed");
    assert_eq!(staged.sha256, expected_hash);
    assert_eq!(staged.bytes, payload_bytes.len() as u64);
    assert!(staged.primary_file.is_file());
    assert!(staged.receipt_path.is_file());
    let receipt: Value =
        serde_json::from_slice(&std::fs::read(&staged.receipt_path).unwrap()).unwrap();
    assert_eq!(receipt["sha256"], expected_hash);
    assert_eq!(receipt["request_id"], "req-hash-test");
    assert_eq!(receipt["format"], "glb");

    // SSRF redirect to another localhost port MUST be blocked before connecting.
    let ssrf_err = fetcher
        .fetch_and_stage(
            &format!("http://127.0.0.1:{cdn_port}/ssrf-redirect"),
            "req-ssrf",
            "glb",
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(ssrf_err, AssetFetchError::BlockedRedirect(_)),
        "expected BlockedRedirect, got {ssrf_err:?}"
    );
    assert_eq!(secret_hits.load(Ordering::SeqCst), 0);

    // Redirect to non-allowlisted external host MUST be blocked.
    let ext_err = fetcher
        .fetch_and_stage(
            &format!("http://127.0.0.1:{cdn_port}/evil-host-redirect"),
            "req-ext",
            "glb",
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(ext_err, AssetFetchError::BlockedRedirect(_)),
        "expected BlockedRedirect, got {ext_err:?}"
    );

    // Oversized asset MUST be rejected.
    let size_err = fetcher
        .fetch_and_stage(
            &format!("http://127.0.0.1:{cdn_port}/oversized.glb"),
            "req-big",
            "glb",
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(size_err, AssetFetchError::FileTooLarge { .. }),
        "expected FileTooLarge, got {size_err:?}"
    );

    // Zip-slip archive rejection (both `../escape` and symlink entry and decompression bomb).
    let zip_dir = tempfile::tempdir().unwrap();

    // 3a. Path traversal (`../evil.txt`)
    let traversal_zip = zip_dir.path().join("traversal.zip");
    {
        let file = std::fs::File::create(&traversal_zip).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file("../escape.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"pwned").unwrap();
        writer.finish().unwrap();
    }
    let err =
        extract_zip_safely(&traversal_zip, &zip_dir.path().join("out1"), 4096, 64).unwrap_err();
    assert!(
        matches!(err, AssetFetchError::UnsafeArchive(_)),
        "got {err:?}"
    );

    // 3b. Symlink entry
    let symlink_zip = zip_dir.path().join("symlink.zip");
    {
        let file = std::fs::File::create(&symlink_zip).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .add_symlink(
                "link.glb",
                "/etc/passwd",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        writer.finish().unwrap();
    }
    let err = extract_zip_safely(&symlink_zip, &zip_dir.path().join("out2"), 4096, 64).unwrap_err();
    assert!(
        matches!(err, AssetFetchError::UnsafeArchive(_)),
        "got {err:?}"
    );

    // 3c. Decompression size bomb (exceeds max_extracted_bytes)
    let bomb_zip = zip_dir.path().join("bomb.zip");
    {
        let file = std::fs::File::create(&bomb_zip).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("huge.glb", opts).unwrap();
        writer.write_all(&vec![0u8; 8192]).unwrap();
        writer.finish().unwrap();
    }
    let err = extract_zip_safely(&bomb_zip, &zip_dir.path().join("out3"), 512, 64).unwrap_err();
    assert!(
        matches!(err, AssetFetchError::DecompressionBomb { .. }),
        "got {err:?}"
    );
}

// ── 4. Async import -> needs_action (project_already_open) -> resolve -> ok ──

#[tokio::test]
async fn async_import_conflict_resolution_resumes_without_redownloading() {
    let reg_dir = tempfile::tempdir().unwrap();
    let staging_dir = tempfile::tempdir().unwrap();
    let gs = make_gateway_state(reg_dir.path());

    // Mock CDN tracks download count to prove `/resolve` NEVER re-downloads!
    let download_count = Arc::new(AtomicUsize::new(0));
    let dl_counter = download_count.clone();
    let (cdn_port, _stop_cdn) = spawn_axum(Router::new().route(
        "/asset.glb",
        get(move || {
            let counter = dl_counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                b"glTF\x02\x00\x00\x00painter-mesh-bytes".to_vec()
            }
        }),
    ))
    .await;

    // Mock Substance Painter adapter MCP endpoint:
    // - handles `load_skill` for `meshy-import`
    // - on `meshy_import__import_asset` with `conflict_policy == "ask"`, returns
    //   `needs_action` + `project_already_open`
    // - on `conflict_policy == "close_and_new"`, returns `ok` + host readback
    let seen_paths = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let seen_paths_handler = seen_paths.clone();
    let (adapter_port, _stop_adapter) = spawn_axum(
        Router::new()
            .route("/health", get(|| async { StatusCode::OK }))
            .route(
                "/mcp",
                post(move |Json(rpc): Json<Value>| {
            let seen_paths = seen_paths_handler.clone();
            async move {
                let id = rpc.get("id").cloned().unwrap_or(json!(1));
                let tool = rpc
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let args = rpc
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                let result = match tool {
                    "load_skill" => json!({
                        "content": [{"type": "text", "text": "{\"loaded\": true}"}],
                        "isError": false
                    }),
                    "meshy_import__import_asset" => {
                        let path = args["path"].as_str().unwrap_or("").to_string();
                        assert!(
                            std::path::Path::new(&path).is_file(),
                            "adapter should receive a real staged file path: {path}"
                        );
                        seen_paths.lock().push(path);
                        let policy = args["conflict_policy"].as_str().unwrap_or("ask");
                        if policy == "ask" {
                            let body = json!({
                                "status": "needs_action",
                                "code": "project_already_open",
                                "message": "A Painter project is currently open with unsaved changes",
                                "dirty": true,
                                "file_name": "hero.spp",
                                "allowed_policies": ["close_and_new", "import_resource"]
                            });
                            json!({
                                "content": [{"type": "text", "text": body.to_string()}],
                                "isError": false
                            })
                        } else {
                            assert_eq!(policy, "close_and_new");
                            let body = json!({
                                "status": "ok",
                                "readback": {
                                    "texture_sets": ["Material_01"],
                                    "layer_count": 2,
                                    "dirty": false
                                }
                            });
                            json!({
                                "content": [{"type": "text", "text": body.to_string()}],
                                "isError": false
                            })
                        }
                    }
                    other => panic!("unexpected backend tool call: {other}"),
                };

                Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result
                }))
            }
        }),
            ),
    )
    .await;

    // Register mock Substance Painter instance with `capabilities.meshy_import`.
    let mut entry = ServiceEntry::new("substance3d-painter", "127.0.0.1", adapter_port);
    entry.version = Some("12.1.5".into());
    entry.adapter_version = Some("0.2.0".into());
    entry.display_name = Some("Painter-Hero".into());
    entry.metadata.insert(
        "mcp_url".into(),
        format!("http://127.0.0.1:{adapter_port}/mcp"),
    );
    entry.extras.insert(
        "capabilities".into(),
        json!({
            "meshy_import": {
                "skill": "meshy-import",
                "tool": "meshy_import__import_asset",
                "formats": ["glb", "fbx", "obj"],
                "accepts_animation": false,
                "max_file_size_mb": 512,
                "readback_guaranteed": true,
                "supports_project_open_options": true
            }
        }),
    );
    let instance_id = entry.instance_id.to_string();
    gs.registry.register(entry).unwrap();

    let webapp_state = WebappState {
        gateway: gs.clone(),
        core_executor: CoreAdapterExecutor::with_installed_provider(gs.clone(), Arc::new(Vec::new)),
        legacy_executor: LegacyBridgeExecutor::new(false, Vec::new()),
        asset_fetcher: AssetFetcher::for_loopback_test(
            vec!["127.0.0.1".to_string()],
            Some(vec![cdn_port]),
            staging_dir.path().to_path_buf(),
            1024 * 1024,
            2 * 1024 * 1024,
        ),
        jobs: WebappJobStore::new(),
        port_conflict_fallback_override: None,
        import_enabled: true,
    };
    let app = build_gateway_router_with_webapp(gs, webapp_state);

    // Verify `GET /webapp/v1/targets` surfaces adapter capabilities cleanly.
    let (status, _, targets_body) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/webapp/v1/targets")
                    .header(header::HOST, "127.0.0.1:19765")
                    .header(header::ORIGIN, "https://www.meshy.ai")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(targets_body["instances"].as_array().unwrap().len(), 1);
    assert_eq!(
        targets_body["instances"][0]["import_contract"]["supports_project_open_options"],
        true
    );
    assert_eq!(targets_body["instances"][0]["transport"], "core_adapter");

    // Start async import -> 202 Accepted.
    let (status, _, accepted) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/webapp/v1/import")
                    .header(header::HOST, "127.0.0.1:19765")
                    .header(header::ORIGIN, "https://www.meshy.ai")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "request_id": "req-painter-1",
                            "dcc_type": "substance3d-painter",
                            "instance_id": instance_id,
                            "url": format!("http://127.0.0.1:{cdn_port}/asset.glb"),
                            "format": "glb",
                            "name": "HeroModel",
                            "conflict_policy": "ask"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "accepted={accepted}");
    let job_id = accepted["job_id"].as_str().unwrap().to_string();
    assert_eq!(accepted["request_id"], "req-painter-1");
    assert_eq!(accepted["status"], "running");
    assert_eq!(accepted["stage"], "downloading");

    // Poll until `needs_action`.
    let mut job_body = Value::Null;
    for _ in 0..50 {
        let (st, _, body) = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!("/webapp/v1/jobs/{job_id}"))
                        .header(header::HOST, "127.0.0.1:19765")
                        .header(header::ORIGIN, "https://www.meshy.ai")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        if body["status"] != "running" {
            job_body = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(job_body["status"], "needs_action", "job={job_body}");
    assert_eq!(job_body["code"], "project_already_open");
    assert_eq!(job_body["details"]["dirty"], true);
    assert_eq!(download_count.load(Ordering::SeqCst), 1);

    // Resolve with `close_and_new` -> 202 Accepted, NO second download!
    let (status, _, resolved) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/webapp/v1/jobs/{job_id}/resolve"))
                    .header(header::HOST, "127.0.0.1:19765")
                    .header(header::ORIGIN, "https://www.meshy.ai")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"conflict_policy": "close_and_new"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "resolved={resolved}");
    assert_eq!(resolved["stage"], "importing");

    // Poll until `ok` with readback.
    let mut final_body = Value::Null;
    for _ in 0..50 {
        let (st, _, body) = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!("/webapp/v1/jobs/{job_id}"))
                        .header(header::HOST, "127.0.0.1:19765")
                        .header(header::ORIGIN, "https://www.meshy.ai")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        if body["status"] != "running" {
            final_body = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(final_body["status"], "ok", "final={final_body}");
    assert_eq!(final_body["readback"]["texture_sets"][0], "Material_01");
    assert_eq!(final_body["readback"]["layer_count"], 2);
    // Crucial: asset was downloaded ONCE and reused verbatim on resolve.
    assert_eq!(download_count.load(Ordering::SeqCst), 1);
    let paths = seen_paths.lock().clone();
    assert_eq!(paths.len(), 2);
    assert_eq!(paths[0], paths[1]);
}

// ── 5. Pluggable LegacyBridgeExecutor ────────────────────────────────────────

#[tokio::test]
async fn legacy_bridge_discovers_forwards_normalizes_zbrush_error_and_hides_when_disabled_or_native_online()
 {
    let reg_dir = tempfile::tempdir().unwrap();
    let gs = make_gateway_state(reg_dir.path());

    // Mock legacy Blender server (succeeds with `body.message`).
    let forwarded_payload = Arc::new(parking_lot::Mutex::new(None::<Value>));
    let forwarded_clone = forwarded_payload.clone();
    let (legacy_blender_port, _stop_legacy_blender) = spawn_axum(
        Router::new()
            .route(
                "/ping",
                get(|| async { Json(json!({"status": "ok", "version": "4.5.0"})) }),
            )
            .route(
                "/import",
                post(move |Json(body): Json<Value>| {
                    let store = forwarded_clone.clone();
                    async move {
                        *store.lock() = Some(body);
                        Json(json!({"message": "Imported into Blender"}))
                    }
                }),
            ),
    )
    .await;

    // Mock legacy ZBrush server (returns HTTP 200 with ZBrush `body.error`).
    let (legacy_zbrush_port, _stop_legacy_zbrush) = spawn_axum(
        Router::new()
            .route("/ping", get(|| async { Json(json!({"status": "ok"})) }))
            .route(
                "/import",
                post(|| async {
                    Json(json!({"error": "ZBrush bridge failed to parse OBJ subtool"}))
                }),
            ),
    )
    .await;

    let slots = vec![
        LegacyPluginSlot {
            dcc_type: "blender".into(),
            display_name: "Blender (Legacy Plugin)".into(),
            port: legacy_blender_port,
            formats: vec!["glb".into(), "fbx".into(), "obj".into()],
            accepts_animation: true,
        },
        LegacyPluginSlot {
            dcc_type: "zbrush".into(),
            display_name: "ZBrush (Legacy Plugin)".into(),
            port: legacy_zbrush_port,
            formats: vec!["obj".into()],
            accepts_animation: false,
        },
    ];

    // 5a. Disabled -> completely invisible (0 discovered targets).
    let disabled = LegacyBridgeExecutor::new(false, slots.clone());
    assert!(disabled.discover_targets(&HashSet::new()).await.is_empty());

    // 5b. Enabled -> discovers both Blender and ZBrush legacy servers.
    let enabled = LegacyBridgeExecutor::new(true, slots.clone());
    let discovered = enabled.discover_targets(&HashSet::new()).await;
    assert_eq!(discovered.len(), 2);
    assert!(
        discovered
            .iter()
            .all(|t| t.transport == TargetTransport::LegacyPlugin)
    );

    // 5c. Mount with enabled legacy bridge & test forwarding + ZBrush error normalization.
    let webapp_state = WebappState {
        gateway: gs.clone(),
        core_executor: CoreAdapterExecutor::with_installed_provider(gs.clone(), Arc::new(Vec::new)),
        legacy_executor: enabled.clone(),
        asset_fetcher: AssetFetcher::new(),
        jobs: WebappJobStore::new(),
        port_conflict_fallback_override: None,
        import_enabled: true,
    };
    let app = build_gateway_router_with_webapp(gs.clone(), webapp_state);

    // Forward to legacy Blender -> ok with normalized `message`.
    let (st, _, accepted) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/webapp/v1/import")
                    .header(header::HOST, "127.0.0.1:19765")
                    .header(header::ORIGIN, "https://www.meshy.ai")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "dcc_type": "blender",
                            "url": "https://assets.meshy.ai/models/chair.glb",
                            "format": "glb",
                            "name": "Chair",
                            "frame_rate": 24,
                            "sim_ready": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED);
    let blender_job = accepted["job_id"].as_str().unwrap().to_string();

    let mut blender_done = Value::Null;
    for _ in 0..40 {
        let (_, _, body) = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!("/webapp/v1/jobs/{blender_job}"))
                        .header(header::HOST, "127.0.0.1:19765")
                        .header(header::ORIGIN, "https://www.meshy.ai")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        if body["status"] != "running" {
            blender_done = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(blender_done["status"], "ok", "body={blender_done}");
    assert_eq!(blender_done["message"], "Imported into Blender");
    let fwd = forwarded_payload.lock().clone().unwrap();
    assert_eq!(fwd["url"], "https://assets.meshy.ai/models/chair.glb");
    assert_eq!(fwd["format"], "glb");
    assert_eq!(fwd["frameRate"], 24.0);
    assert_eq!(fwd["name"], "Chair");
    assert_eq!(fwd["simReady"], true);

    // Forward to legacy ZBrush -> normalizes HTTP 200 `{ "error": "..." }` into job `error`.
    let (st, _, zb_accepted) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/webapp/v1/import")
                    .header(header::HOST, "127.0.0.1:19765")
                    .header(header::ORIGIN, "https://www.meshy.ai")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "dcc_type": "zbrush",
                            "url": "https://assets.meshy.ai/models/bust.obj",
                            "format": "obj"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED);
    let zb_job = zb_accepted["job_id"].as_str().unwrap().to_string();

    let mut zb_done = Value::Null;
    for _ in 0..40 {
        let (_, _, body) = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!("/webapp/v1/jobs/{zb_job}"))
                        .header(header::HOST, "127.0.0.1:19765")
                        .header(header::ORIGIN, "https://www.meshy.ai")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        if body["status"] != "running" {
            zb_done = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(zb_done["status"], "error", "zb={zb_done}");
    assert_eq!(
        zb_done["message"],
        "ZBrush bridge failed to parse OBJ subtool"
    );

    // 5d. Register a native Core Blender adapter -> legacy Blender MUST become invisible
    //     while legacy ZBrush remains visible!
    let mut native_blender = ServiceEntry::new("blender", "127.0.0.1", 19991);
    native_blender.version = Some("4.5.2".into());
    gs.registry.register(native_blender).unwrap();

    let (st, _, targets) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/webapp/v1/targets")
                    .header(header::HOST, "127.0.0.1:19765")
                    .header(header::ORIGIN, "https://www.meshy.ai")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let list = targets["instances"].as_array().unwrap();
    let blenders: Vec<&Value> = list.iter().filter(|i| i["dcc_type"] == "blender").collect();
    assert_eq!(blenders.len(), 1);
    assert_eq!(blenders[0]["transport"], "core_adapter");
    let zbrushes: Vec<&Value> = list.iter().filter(|i| i["dcc_type"] == "zbrush").collect();
    assert_eq!(zbrushes.len(), 1);
    assert_eq!(zbrushes[0]["transport"], "legacy_plugin");
}

// ── 6. Target disambiguation, host-not-running, validation, and gateway.json ─

#[tokio::test]
async fn import_validation_disambiguation_and_not_running_contracts() {
    let reg_dir = tempfile::tempdir().unwrap();
    let gs = make_gateway_state(reg_dir.path());

    // Register TWO live Blender instances to test `409 ambiguous_instance`.
    let b1 = ServiceEntry::new("blender", "127.0.0.1", 18801);
    let b2 = ServiceEntry::new("blender", "127.0.0.1", 18802);
    gs.registry.register(b1).unwrap();
    gs.registry.register(b2).unwrap();

    let installed = vec![
        InstalledDccInfo {
            dcc_type: "maya".into(),
            display_name: "Maya".into(),
            adapter_version: Some("0.1.3".into()),
            per_project: false,
            can_auto_launch: true,
            installed: true,
        },
        InstalledDccInfo {
            dcc_type: "unity".into(),
            display_name: "Unity".into(),
            adapter_version: Some("0.1.3".into()),
            per_project: true,
            can_auto_launch: false,
            installed: true,
        },
    ];

    let webapp_state = WebappState {
        gateway: gs.clone(),
        core_executor: CoreAdapterExecutor::with_installed_provider(
            gs.clone(),
            Arc::new(move || installed.clone()),
        ),
        legacy_executor: LegacyBridgeExecutor::new(false, Vec::new()),
        asset_fetcher: AssetFetcher::new(),
        jobs: WebappJobStore::new(),
        port_conflict_fallback_override: None,
        import_enabled: true,
    };
    let app = build_gateway_router_with_webapp(gs, webapp_state);

    // Ambiguous instance -> 409 with 2 candidates.
    let (st, _, body) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/webapp/v1/import")
                    .header(header::HOST, "127.0.0.1:19765")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "dcc_type": "blender",
                            "url": "https://assets.meshy.ai/a.glb",
                            "format": "glb"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["code"], "ambiguous_instance");
    assert_eq!(body["candidates"].as_array().unwrap().len(), 2);

    // Global launchable host not running without confirmation -> 409 host_not_running.
    let (st, _, body) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/webapp/v1/import")
                    .header(header::HOST, "127.0.0.1:19765")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "dcc_type": "maya",
                            "url": "https://assets.meshy.ai/a.fbx",
                            "format": "fbx"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["code"], "host_not_running");
    assert_eq!(body["can_auto_launch"], true);

    // Per-project host not running -> 409 project_host_not_running.
    let (st, _, body) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/webapp/v1/import")
                    .header(header::HOST, "127.0.0.1:19765")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "dcc_type": "unity",
                            "url": "https://assets.meshy.ai/a.fbx",
                            "format": "fbx"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["code"], "project_host_not_running");
    assert_eq!(body["per_project"], true);

    // Uninstalled DCC -> 404 adapter_not_installed.
    let (st, _, body) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/webapp/v1/import")
                    .header(header::HOST, "127.0.0.1:19765")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "dcc_type": "houdini",
                            "url": "https://assets.meshy.ai/a.glb",
                            "format": "glb"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "adapter_not_installed");

    // Forbidden `tool_slug`, arbitrary local path, and non-allowlisted URL -> 400 Bad Request.
    for payload in [
        json!({"dcc_type": "blender", "url": "https://assets.meshy.ai/a.glb", "format": "glb", "tool_slug": "blender.exec"}),
        json!({"dcc_type": "blender", "url": "/etc/passwd", "format": "glb"}),
        json!({"dcc_type": "blender", "url": "https://evil.example/a.glb", "format": "glb"}),
        json!({"dcc_type": "blender", "url": "https://assets.meshy.ai/a.glb", "format": "glb", "path": "/tmp/a.glb"}),
    ] {
        let (st, _, _) = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/webapp/v1/import")
                        .header(header::HOST, "127.0.0.1:19765")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(payload.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400 for {payload}");
    }
}

#[test]
fn gateway_discovery_file_writes_atomically_cleans_up_and_preserves_successor() {
    let dir = tempfile::tempdir().unwrap();
    let custom_path = gateway_discovery_path_with(Some(dir.path().to_path_buf()), None);
    assert_eq!(custom_path, dir.path().join("gateway.json"));

    let default_path = gateway_discovery_path_with(None, Some(dir.path().to_path_buf()));
    assert_eq!(
        default_path,
        dir.path().join(".meshy-dcc").join("gateway.json")
    );

    let addr: SocketAddr = "127.0.0.1:29765".parse().unwrap();
    let record = GatewayDiscoveryRecord::from_addr(addr, "0.2.4");
    assert!(record.port_conflict_fallback);
    assert_eq!(record.url, "http://127.0.0.1:29765");

    {
        let _guard = GatewayDiscoveryFileGuard::create_at(custom_path.clone(), &record).unwrap();
        let read_back = read_discovery_record(&custom_path).unwrap();
        assert_eq!(read_back.port, 29765);
        assert_eq!(read_back.pid, std::process::id());
    }
    assert!(
        !custom_path.exists(),
        "gateway.json must be cleaned up on graceful exit"
    );

    // If a successor overwrites gateway.json with a new port, dropping the old guard preserves it.
    let old_guard = GatewayDiscoveryFileGuard::create_at(custom_path.clone(), &record).unwrap();
    let successor = GatewayDiscoveryRecord::from_addr("127.0.0.1:19765".parse().unwrap(), "0.2.4");
    assert!(!successor.port_conflict_fallback);
    let _new_guard = GatewayDiscoveryFileGuard::create_at(custom_path.clone(), &successor).unwrap();
    drop(old_guard);
    let still_present = read_discovery_record(&custom_path).unwrap();
    assert_eq!(still_present.port, 19765);
}

#[test]
fn discover_installed_dccs_classifies_global_hosts_as_auto_launchable_and_project_hosts_as_per_project()
 {
    use super::core_adapter::{catalog_launch_template, classify_installed_dccs_from_receipts};
    use meshy_dcc_lifecycle::application::install::receipt::InstallReceipt;
    use std::path::PathBuf;

    const CATALOG_YAML: &str = include_str!("../../../../../meshy-dcc-catalog.yml");
    let entries = meshy_dcc_catalog::load_from_str(CATALOG_YAML).expect("load bundled catalog");
    let dir = tempfile::tempdir().unwrap();

    let make_receipt = |dcc: &str, project: Option<PathBuf>| InstallReceipt {
        dcc_type: dcc.to_string(),
        adapter_version: "0.1.3".to_string(),
        core_version: "0.2.4".to_string(),
        installed_at: 1_700_000_000,
        project,
        package_dir: None,
    };

    // Even if a global host receipt happens to record an incidental project path,
    // catalog metadata keeps it global and auto-launchable.
    let receipts = vec![
        make_receipt("blender", Some(PathBuf::from("/tmp/incidental-project"))),
        make_receipt("substance3d_painter", None),
        make_receipt("maya", None),
        make_receipt("3dsmax", None),
        make_receipt("houdini", None),
        make_receipt("unity", Some(PathBuf::from("/tmp/unity-proj"))),
        make_receipt("unreal", Some(PathBuf::from("/tmp/unreal-proj"))),
        make_receipt("godot", Some(PathBuf::from("/tmp/godot-proj"))),
        make_receipt("freecad", Some(PathBuf::from("/tmp/freecad-proj"))),
        make_receipt("openscad", Some(PathBuf::from("/tmp/openscad-proj"))),
        make_receipt("material-maker", Some(PathBuf::from("/tmp/mm-proj"))),
    ];

    let classified = classify_installed_dccs_from_receipts(&entries, &receipts, dir.path(), None);
    let find = |dcc: &str| {
        classified
            .iter()
            .find(|item| item.dcc_type == dcc)
            .unwrap_or_else(|| panic!("missing classified entry for {dcc}"))
    };

    for global in [
        "blender",
        "substance3d_painter",
        "maya",
        "3dsmax",
        "houdini",
    ] {
        let info = find(global);
        assert!(!info.per_project, "expected {global} per_project == false");
        assert!(
            info.can_auto_launch,
            "expected {global} can_auto_launch == true"
        );
        assert!(
            catalog_launch_template(global).is_some(),
            "expected catalog launch template for {global}"
        );
    }

    for per_proj in [
        "unity",
        "unreal",
        "godot",
        "freecad",
        "openscad",
        "material-maker",
    ] {
        let info = find(per_proj);
        assert!(info.per_project, "expected {per_proj} per_project == true");
        assert!(
            !info.can_auto_launch,
            "expected {per_proj} can_auto_launch == false"
        );
        assert!(
            catalog_launch_template(per_proj).is_none(),
            "expected no global launch template for {per_proj}"
        );
    }
}

/// A launch plan an older install recorded only in the transition registry
/// still makes its host auto-launchable; that registry is only read.
#[test]
fn discover_installed_dccs_reads_launch_plans_of_the_transition_registry() {
    use super::core_adapter::classify_installed_dccs_from_receipts;
    use meshy_dcc_lifecycle::application::install::receipt::InstallReceipt;

    let entries =
        meshy_dcc_catalog::load_from_str(include_str!("../../../../../meshy-dcc-catalog.yml"))
            .expect("load bundled catalog");
    let receipts = vec![InstallReceipt {
        dcc_type: "custom-host".to_string(),
        adapter_version: "0.1.3".to_string(),
        core_version: "0.2.4".to_string(),
        installed_at: 1_700_000_000,
        project: None,
        package_dir: None,
    }];
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let legacy = dir.path().join("legacy");
    let launchable = |transition: Option<&std::path::Path>| {
        let classified =
            classify_installed_dccs_from_receipts(&entries, &receipts, &registry, transition);
        assert_eq!(classified.len(), 1);
        classified[0].can_auto_launch
    };

    assert!(!launchable(Some(&legacy)));
    let plans = legacy.join(meshy_dcc_lifecycle::domain::start_instance::LAUNCH_PLAN_DIR_NAME);
    std::fs::create_dir_all(&plans).unwrap();
    std::fs::write(plans.join("custom_host.json"), "{}").unwrap();
    assert!(!launchable(None));
    assert!(launchable(Some(&legacy)));
    assert!(!registry.exists());
}

#[test]
fn classify_ignores_not_yet_available_catalog_placeholders() {
    use super::core_adapter::classify_installed_dccs_from_receipts;
    use meshy_dcc_lifecycle::application::install::receipt::InstallReceipt;
    use std::path::PathBuf;

    const CATALOG_YAML: &str = include_str!("../../../../../meshy-dcc-catalog.yml");
    let entries = meshy_dcc_catalog::load_from_str(CATALOG_YAML).expect("load bundled catalog");
    let dir = tempfile::tempdir().unwrap();

    // A connector that is still a placeholder in the bundled catalog (no install
    // block) can be installed from a newer signed catalog; its receipt must decide
    // whether it is per-project instead of the placeholder's empty defaults.
    let receipt = InstallReceipt {
        dcc_type: "openusd".to_string(),
        adapter_version: "0.1.0".to_string(),
        core_version: "0.3.0".to_string(),
        installed_at: 1_700_000_000,
        project: Some(PathBuf::from("/tmp/openusd-proj")),
        package_dir: None,
    };
    let classified = classify_installed_dccs_from_receipts(&entries, &[receipt], dir.path(), None);
    let info = classified
        .iter()
        .find(|item| item.dcc_type == "openusd")
        .expect("openusd classified");
    assert!(
        info.per_project,
        "openusd receipt with a project is per-project"
    );
    assert!(!info.can_auto_launch);
}

#[tokio::test]
async fn webapp_status_and_targets_expose_ui_url_and_auto_launch_uses_launching_host_stage() {
    let dir = tempfile::tempdir().unwrap();
    let gw = make_gateway_state(dir.path());
    let mut webapp = WebappState::from_gateway(gw.clone());
    webapp.import_enabled = true;
    webapp.core_executor = CoreAdapterExecutor::with_installed_provider(
        gw.clone(),
        Arc::new(|| {
            vec![InstalledDccInfo {
                dcc_type: "blender".into(),
                display_name: "Blender".into(),
                adapter_version: Some("0.1.3".into()),
                per_project: false,
                can_auto_launch: true,
                installed: true,
            }]
        }),
    );
    let app = build_gateway_router_with_webapp(gw, webapp);

    let (st, _, status_body) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/webapp/v1/status")
                    .header(header::HOST, "127.0.0.1:19765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(status_body["ui_url"], "http://127.0.0.1:19765/admin");

    let (st, _, targets_body) = read_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/webapp/v1/targets")
                    .header(header::HOST, "127.0.0.1:19765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(targets_body["ui_url"], "http://127.0.0.1:19765/admin");

    // Confirmed auto-launch immediately returns 202 Accepted with stage "launching_host".
    let (st, _, accepted) = read_json(
        app.oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/webapp/v1/import")
                .header(header::HOST, "127.0.0.1:19765")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "dcc_type": "blender",
                        "url": "https://assets.meshy.ai/models/abc/hero.glb",
                        "format": "glb",
                        "auto_launch_confirmed": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED);
    assert_eq!(accepted["stage"], "launching_host");
}

#[cfg(feature = "admin")]
#[tokio::test]
async fn root_route_redirects_to_admin_preserving_query_params() {
    let dir = tempfile::tempdir().unwrap();
    let gw = make_gateway_state(dir.path());
    let admin = crate::gateway::admin::state::AdminState::new(gw.clone());
    let app = crate::gateway::router::build_gateway_router_with_admin(gw, Some(admin), "/admin");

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
}
