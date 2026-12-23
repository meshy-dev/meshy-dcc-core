//! Focused tests for basic Admin endpoint contracts.

#[cfg(all(test, feature = "admin"))]
mod endpoint_contracts {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::Router;
    use axum::body::to_bytes;
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use tokio::sync::{RwLock, broadcast, watch};
    use tower::ServiceExt;

    use crate::gateway::admin::application::router::{build_admin_router, build_v1_debug_router};
    use crate::gateway::admin::state::AdminState;
    use crate::gateway::state::GatewayState;
    use meshy_dcc_transport::discovery::file_registry::FileRegistry;

    fn make_gateway_state() -> GatewayState {
        let dir = tempfile::tempdir().unwrap();
        let registry = std::sync::Arc::new(FileRegistry::new(dir.path()).unwrap());
        let (yield_tx, _) = watch::channel(false);
        let (events_tx, _) = broadcast::channel::<String>(8);
        GatewayState {
            ingress: std::sync::Arc::new(
                crate::gateway::http_limits::GatewayIngressState::from_env(),
            ),
            resilience: std::sync::Arc::new(Default::default()),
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
            server_name: "test-gateway".into(),
            server_version: "0.0.0-test".into(),
            own_host: "127.0.0.1".into(),
            own_port: 19765,
            http_client: reqwest::Client::new(),
            no_redirect_http_client: crate::gateway::state::default_no_redirect_http_client(),
            readiness_cache: Arc::new(crate::gateway::state::ReadinessCache::default()),
            yield_tx: Arc::new(yield_tx),
            events_tx: Arc::new(events_tx),
            protocol_version: Arc::new(RwLock::new(None)),
            resource_subscriptions: Arc::new(RwLock::new(std::collections::HashMap::new())),
            client_attribution: Arc::new(
                crate::gateway::caller_attribution::ClientAttributionStore::default(),
            ),
            pending_calls: Arc::new(RwLock::new(std::collections::HashMap::new())),
            subscriber: crate::gateway::sse_subscriber::SubscriberManager::default(),
            allow_unknown_tools: false,
            policy: Arc::new(crate::gateway::GatewayPolicy::default()),
            adapter_version: None,
            adapter_dcc: None,
            capability_index: Arc::new(crate::gateway::capability::CapabilityIndex::new()),
            search_cache: Arc::new(crate::gateway::capability::search_cache::SearchCache::new(
                Default::default(),
            )),
            event_log: Arc::new(Default::default()),
            #[cfg(feature = "prometheus")]
            gateway_metrics: Arc::new(crate::gateway::event_log::GatewayMetrics::new()),
            middleware_chain: Arc::new(crate::gateway::middleware::MiddlewareChain::new()),
            instance_diagnostics: Arc::new(
                crate::gateway::instance_diagnostics::InstanceDiagnosticsStore::new(),
            ),
            traffic_capture: Arc::new(crate::gateway::traffic::TrafficCapture::disabled()),
            search_telemetry: Arc::new(
                crate::gateway::search_telemetry::SearchTelemetryStore::new(),
            ),
            debug_routes_enabled: false,
            auth: std::sync::Arc::new(crate::gateway::security::GatewayAuth::disabled()),
            update_manifest_url: None,
            gateway_persist: false,
            gateway_idle_timeout_secs: 30,
            semantic_search_enabled: false,
            #[cfg(feature = "admin-persist-sqlite")]
            admin_sqlite_lane: None,
        }
    }

    fn make_admin_state() -> AdminState {
        AdminState::new(make_gateway_state())
    }

    fn admin_router() -> Router {
        build_admin_router(make_admin_state())
    }

    fn debug_router() -> Router {
        build_v1_debug_router(make_admin_state())
    }

    fn gateway_router_with_admin(gateway: GatewayState) -> Router {
        crate::gateway::build_gateway_router_with_admin(
            gateway.clone(),
            Some(AdminState::new(gateway)),
            "/admin",
        )
    }

    async fn body_json(router: Router, uri: &str) -> (StatusCode, Value) {
        let resp = router
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        (status, body)
    }

    async fn request_json(
        router: Router,
        method: &str,
        uri: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let resp = router
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        (status, body)
    }

    async fn body_html(router: Router, uri: &str) -> (StatusCode, String, String) {
        let resp = router
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap();
        let body = String::from_utf8_lossy(&bytes).to_string();
        (status, ct, body)
    }

    #[tokio::test]
    async fn test_admin_ui_returns_html() {
        let (status, ct, _) = body_html(admin_router(), "/").await;
        assert_eq!(status, StatusCode::OK);
        assert!(ct.contains("text/html"), "expected text/html, got {ct}");
    }

    #[tokio::test]
    async fn test_admin_html_has_title() {
        let (_, _, html) = body_html(admin_router(), "/").await;
        assert!(
            html.contains("<title>") && (html.contains("Meshy DCC") || html.contains("Admin")),
            "HTML missing expected <title> content"
        );
    }

    #[tokio::test]
    async fn test_admin_html_contains_api_references() {
        let (_, _, html) = body_html(admin_router(), "/").await;
        for endpoint in &["instances", "tools", "health", "traces", "stats"] {
            assert!(
                html.contains(endpoint),
                "HTML missing reference to '{endpoint}'"
            );
        }
    }

    #[tokio::test]
    async fn test_admin_html_contains_traces_and_stats_panels() {
        let (_, _, html) = body_html(admin_router(), "/").await;
        // Vite minifies JSX; assert stable API paths and panel strings from the bundle.
        for needle in [
            "/traces?limit=",
            "/stats?range=",
            "trace-row",
            "No traces recorded.",
        ] {
            assert!(html.contains(needle), "HTML missing {needle}");
        }
        assert!(
            html.contains("data-panel"),
            "HTML missing data-panel attribute hooks"
        );
    }

    #[tokio::test]
    async fn test_admin_html_is_valid_doctype() {
        let (_, _, html) = body_html(admin_router(), "/").await;
        let trimmed = html.trim_start().to_lowercase();
        assert!(
            trimmed.starts_with("<!doctype html>"),
            "HTML must start with <!DOCTYPE html>"
        );
    }

    #[tokio::test]
    async fn test_admin_instances_returns_json_array() {
        let (status, body) = body_json(admin_router(), "/api/instances").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body["instances"].is_array(),
            "expected 'instances' array, got {body}"
        );
    }

    #[tokio::test]
    async fn test_admin_instances_empty_without_dccs() {
        let (_, body) = body_json(admin_router(), "/api/instances").await;
        assert!(body["instances"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_admin_health_returns_ok() {
        let (status, body) = body_json(admin_router(), "/api/health").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["status"].as_str(),
            Some("ok"),
            "expected status=ok, got {body}"
        );
        assert_eq!(
            body["service"]["cloud_enabled"].as_bool(),
            Some(cfg!(feature = "import")),
            "expected service.cloud_enabled to match compiled meshy-cloud/import feature, got {body}"
        );
    }

    #[tokio::test]
    async fn test_admin_health_has_uptime_secs() {
        let (_, body) = body_json(admin_router(), "/api/health").await;
        assert!(
            body["uptime_secs"].as_u64().is_some(),
            "expected uptime_secs >= 0"
        );
    }

    #[tokio::test]
    async fn test_admin_health_instances_total_is_zero() {
        let (_, body) = body_json(admin_router(), "/api/health").await;
        assert_eq!(body["instances_total"].as_u64(), Some(0));
    }

    #[tokio::test]
    async fn test_admin_health_has_instances_ready_field() {
        let (_, body) = body_json(admin_router(), "/api/health").await;
        assert!(
            body.get("instances_ready").is_some(),
            "expected instances_ready field"
        );
    }

    #[tokio::test]
    async fn test_admin_health_includes_job_persistence_summary() {
        let (_, body) = body_json(admin_router(), "/api/health").await;
        assert_eq!(body["job_persistence"]["instances"], serde_json::json!([]));
        assert_eq!(body["job_persistence"]["degraded_instances"], 0);
        assert_eq!(body["job_persistence"]["disabled_instances"], 0);
    }

    #[tokio::test]
    async fn test_admin_and_debug_health_expose_the_same_persistence_shape() {
        let (_, admin) = body_json(admin_router(), "/api/health").await;
        let (_, debug) = body_json(debug_router(), "/v1/debug/health").await;
        assert_eq!(admin["job_persistence"], debug["job_persistence"]);
    }

    #[tokio::test]
    async fn unsafe_http_registration_is_not_reported_ready_by_admin_routes() {
        let mut gateway = make_gateway_state();
        gateway.backend_timeout = Duration::from_millis(25);
        let app = gateway_router_with_admin(gateway);

        let (register_status, _) = request_json(
            app.clone(),
            "POST",
            "/v1/instances/register",
            json!({
                "instance_id": "11111111-1111-4111-8111-111111111111",
                "dcc_type": "maya",
                "mcp_url": "http://127.0.0.1:9/mcp"
            }),
        )
        .await;
        assert_eq!(register_status, StatusCode::OK);

        let (_, health) = body_json(app.clone(), "/admin/api/health").await;
        assert_eq!(health["instances_ready"], 0, "{health}");
        assert_eq!(health["instances_total"], 0, "{health}");
        assert_eq!(health["instances_rejected"], 1, "{health}");
        assert_eq!(health["status"], "degraded", "{health}");

        let (_, reliability) = body_json(app.clone(), "/admin/api/reliability").await;
        assert_eq!(
            reliability["capability_funnel"]["instances_ready"], 0,
            "{reliability}"
        );
        assert_eq!(
            reliability["capability_funnel"]["instances_total"], 0,
            "{reliability}"
        );
        assert_eq!(
            reliability["capability_funnel"]["instances_rejected"], 1,
            "{reliability}"
        );
        assert_eq!(reliability["status"], "degraded", "{reliability}");

        let (dispatch_status, dispatch) = request_json(
            app,
            "POST",
            "/mcp/dcc/maya",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "health-contract-test", "version": "1.0"}
                }
            }),
        )
        .await;
        assert_eq!(dispatch_status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(dispatch["kind"], "unsafe-backend-target", "{dispatch}");
    }

    #[tokio::test]
    async fn mixed_safe_and_unsafe_instances_count_only_dispatchable_backend_as_ready() {
        let mut gateway = make_gateway_state();
        gateway.backend_timeout = Duration::from_millis(25);

        let mut safe =
            meshy_dcc_transport::discovery::types::ServiceEntry::new("blender", "127.0.0.1", 18812);
        safe.metadata.insert(
            "mcp_url".to_string(),
            "http://127.0.0.1:18812/mcp".to_string(),
        );
        safe.metadata.insert(
            "discovery_mcp_url".to_string(),
            "http://127.0.0.1:18813/mcp".to_string(),
        );
        gateway.registry.register(safe).unwrap();

        let app = gateway_router_with_admin(gateway);
        let (register_status, _) = request_json(
            app.clone(),
            "POST",
            "/v1/instances/register",
            json!({
                "instance_id": "22222222-2222-4222-8222-222222222222",
                "dcc_type": "photoshop",
                "mcp_url": "http://127.0.0.1:9/mcp"
            }),
        )
        .await;
        assert_eq!(register_status, StatusCode::OK);

        let (_, health) = body_json(app.clone(), "/admin/api/health").await;
        assert_eq!(health["instances_ready"], 1, "{health}");
        assert_eq!(health["instances_total"], 1, "{health}");
        assert_eq!(health["instances_rejected"], 1, "{health}");
        assert_eq!(health["status"], "ok", "{health}");

        let (_, reliability) = body_json(app, "/admin/api/reliability").await;
        assert_eq!(
            reliability["capability_funnel"]["instances_ready"], 1,
            "{reliability}"
        );
        assert_eq!(
            reliability["capability_funnel"]["instances_total"], 1,
            "{reliability}"
        );
        assert_eq!(
            reliability["capability_funnel"]["instances_rejected"], 1,
            "{reliability}"
        );
        assert_eq!(reliability["status"], "ok", "{reliability}");
    }

    #[tokio::test]
    async fn proxy_ignores_unsafe_available_registration_before_selecting_safe_busy_backend() {
        let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend_listener.local_addr().unwrap().port();
        let backend = Router::new().route(
            "/mcp",
            axum::routing::post(|| async { axum::Json(json!({"routed": "safe"})) }),
        );
        let backend_task = tokio::spawn(async move {
            axum::serve(backend_listener, backend).await.unwrap();
        });

        let gateway = make_gateway_state();
        let mut safe = meshy_dcc_transport::discovery::types::ServiceEntry::new(
            "maya",
            "127.0.0.1",
            backend_port,
        );
        safe.instance_id = uuid::Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        safe.status = meshy_dcc_transport::discovery::types::ServiceStatus::Busy;
        gateway.registry.register(safe).unwrap();

        let app = gateway_router_with_admin(gateway);
        let (register_status, _) = request_json(
            app.clone(),
            "POST",
            "/v1/instances/register",
            json!({
                "instance_id": "33333333-3333-4333-8333-333333333333",
                "dcc_type": "maya",
                "mcp_url": "http://127.0.0.1:9/mcp"
            }),
        )
        .await;
        assert_eq!(register_status, StatusCode::OK);

        let (status, payload) = request_json(
            app,
            "POST",
            "/mcp/dcc/maya",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "safe-candidate-test", "version": "1.0"}
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{payload}");
        assert_eq!(payload["routed"], "safe", "{payload}");

        backend_task.abort();
    }

    #[tokio::test]
    async fn test_health_collector_projects_multiple_backends_and_failures() {
        let healthy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let healthy_port = healthy_listener.local_addr().unwrap().port();
        let healthy_app = Router::new().route(
            "/health",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "job_persistence": {
                        "state": "healthy",
                        "consecutive_failures": 0,
                        "last_error_kind": "readonly"
                    }
                }))
            }),
        );
        let healthy_task = tokio::spawn(async move {
            axum::serve(healthy_listener, healthy_app).await.unwrap();
        });

        let malformed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let malformed_port = malformed_listener.local_addr().unwrap().port();
        let malformed_app = Router::new().route(
            "/health",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "job_persistence": {
                        "state": "not-a-state",
                        "last_error_kind": {"path": "C:/secret/jobs.sqlite3"}
                    }
                }))
            }),
        );
        let malformed_task = tokio::spawn(async move {
            axum::serve(malformed_listener, malformed_app)
                .await
                .unwrap();
        });

        let timeout_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let timeout_port = timeout_listener.local_addr().unwrap().port();
        let timeout_task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = timeout_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    drop(socket);
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut gateway = make_gateway_state();
        gateway.registry = Arc::new(FileRegistry::new(dir.path()).unwrap());
        gateway.backend_timeout = Duration::from_millis(25);
        gateway
            .registry
            .register(meshy_dcc_transport::discovery::types::ServiceEntry::new(
                "maya",
                "127.0.0.1",
                healthy_port,
            ))
            .unwrap();
        gateway
            .registry
            .register(meshy_dcc_transport::discovery::types::ServiceEntry::new(
                "blender",
                "127.0.0.1",
                malformed_port,
            ))
            .unwrap();
        gateway
            .registry
            .register(meshy_dcc_transport::discovery::types::ServiceEntry::new(
                "photoshop",
                "127.0.0.1",
                timeout_port,
            ))
            .unwrap();

        let (_, body) = body_json(
            build_admin_router(AdminState::new(gateway.clone())),
            "/api/health",
        )
        .await;
        let instances = body["job_persistence"]["instances"].as_array().unwrap();
        assert_eq!(instances.len(), 3, "{body}");
        let maya = instances.iter().find(|v| v["dcc_type"] == "maya").unwrap();
        assert_eq!(maya["state"], "healthy");
        assert_eq!(maya["last_error_kind"], "readonly");
        let blender = instances
            .iter()
            .find(|v| v["dcc_type"] == "blender")
            .unwrap();
        assert_eq!(blender["state"], "unavailable");
        assert_eq!(blender["last_error_kind"], "backend");
        let photoshop = instances
            .iter()
            .find(|v| v["dcc_type"] == "photoshop")
            .unwrap();
        assert_eq!(photoshop["state"], "unavailable");
        assert!(photoshop["last_error_kind"].is_null());

        healthy_task.abort();
        malformed_task.abort();
        timeout_task.abort();
    }

    #[tokio::test]
    async fn test_admin_health_includes_limits_and_circuits() {
        let (_, body) = body_json(admin_router(), "/api/health").await;
        assert!(body.get("limits").is_some(), "expected limits object");
        assert!(body.get("circuits").is_some(), "expected circuits object");
        assert!(body.get("rss_bytes").is_some(), "expected rss_bytes field");
        assert_eq!(body["response_format"]["default"], "toon");
        assert_eq!(
            body["response_format"]["token_estimator"],
            "meshy-dcc-byte4-v1"
        );
    }

    #[tokio::test]
    async fn test_admin_tools_returns_json_array() {
        let (status, body) = body_json(admin_router(), "/api/tools").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body["tools"].is_array(),
            "expected 'tools' array, got {body}"
        );
    }

    #[tokio::test]
    async fn test_admin_tools_empty_without_dccs() {
        let (_, body) = body_json(admin_router(), "/api/tools").await;
        assert!(body["tools"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_admin_unknown_path_returns_404() {
        let resp = admin_router()
            .oneshot(
                Request::builder()
                    .uri("/api/doesnotexist")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_json_endpoints_content_type() {
        for uri in [
            "/api/instances",
            "/api/health",
            "/api/tools",
            "/api/skills",
            "/api/calls",
            "/api/logs",
            "/api/feedback",
            "/api/stats",
            "/api/governance",
            "/api/artifacts",
            "/api/traces",
            "/api/workflows",
        ] {
            let resp = admin_router()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(
                ct.contains("application/json"),
                "endpoint {uri} must return application/json, got '{ct}'"
            );
        }
    }

    async fn send(router: Router, req: Request<axum::body::Body>) -> (StatusCode, Value) {
        let resp = router.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn get_from(origin: Option<&str>, host: &str) -> Request<axum::body::Body> {
        let mut builder = Request::builder()
            .uri("/admin/api/health")
            .header("host", host);
        if let Some(origin) = origin {
            builder = builder.header("origin", origin);
        }
        builder.body(axum::body::Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn browser_requests_from_other_sites_are_refused() {
        let app = gateway_router_with_admin(make_gateway_state());
        let (status, body) = send(
            app.clone(),
            get_from(Some("https://evil.example"), "127.0.0.1:19765"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "origin_not_allowed");

        // DNS rebinding: same-origin, but on a name that is not an address.
        let (status, _) = send(
            app.clone(),
            get_from(Some("http://evil.example:19765"), "evil.example:19765"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // The admin page itself, a remote browser by IP, and non-browser clients.
        for (origin, host) in [
            (Some("http://127.0.0.1:19765"), "127.0.0.1:19765"),
            (Some("http://192.168.1.20:19765"), "192.168.1.20:19765"),
            (None, "studio-pc.local:19765"),
        ] {
            let (status, _) = send(app.clone(), get_from(origin, host)).await;
            assert_eq!(status, StatusCode::OK, "{origin:?} @ {host}");
        }
    }

    #[tokio::test]
    async fn cors_reflects_only_allowed_origins() {
        let app = gateway_router_with_admin(make_gateway_state());
        let preflight = |origin: &str| {
            Request::builder()
                .method("OPTIONS")
                .uri("/admin/api/agents/skill")
                .header("host", "127.0.0.1:19765")
                .header("origin", origin)
                .header("access-control-request-method", "POST")
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let allowed = app
            .clone()
            .oneshot(preflight("http://127.0.0.1:19765"))
            .await
            .unwrap();
        assert_eq!(
            allowed.headers()["access-control-allow-origin"],
            "http://127.0.0.1:19765"
        );
        let refused = app
            .oneshot(preflight("https://evil.example"))
            .await
            .unwrap();
        assert!(
            !refused
                .headers()
                .contains_key("access-control-allow-origin")
        );
    }

    fn post_json(uri: &str, body: Value, peer: Option<[u8; 4]>) -> Request<axum::body::Body> {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        if let Some(ip) = peer {
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    ip, 50000,
                ))));
        }
        req
    }

    #[tokio::test]
    async fn product_changes_are_local_only_and_validated() {
        let app = admin_router();
        for peer in [None, Some([192, 168, 1, 9])] {
            let (status, body) = send(
                app.clone(),
                post_json("/api/agents/skill", json!({"agents": ["cursor"]}), peer),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{peer:?}");
            assert_eq!(body["error"], "local_only");
        }
        let (status, body) = send(
            app.clone(),
            post_json(
                "/api/connectors/install",
                json!({"dcc_type": "--execute"}),
                Some([127, 0, 0, 1]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_dcc_type");
        let (status, body) = send(
            app.clone(),
            post_json(
                "/api/connectors/install",
                json!({"dcc_type": "unity", "project": "relative/dir"}),
                Some([127, 0, 0, 1]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_project");
        let (status, body) = send(
            app,
            post_json(
                "/api/connectors/install",
                json!({"dcc_type": "blender", "dcc_path": "Blender.app"}),
                Some([127, 0, 0, 1]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_dcc_path");
    }

    #[tokio::test]
    async fn report_is_local_only_and_needs_a_summary() {
        let app = admin_router();
        for peer in [None, Some([192, 168, 1, 9])] {
            let (status, body) = send(
                app.clone(),
                post_json("/api/report", json!({"summary": "it broke"}), peer),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{peer:?}");
            assert_eq!(body["error"], "local_only");
        }
        for summary in ["", "  ", &"x".repeat(4001), "a\u{0}b"] {
            let (status, body) = send(
                app.clone(),
                post_json(
                    "/api/report",
                    json!({"summary": summary}),
                    Some([127, 0, 0, 1]),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{summary:?}");
            assert_eq!(body["error"], "invalid_summary");
        }
    }

    #[tokio::test]
    async fn connector_activity_accepts_only_form_actions_and_known_hosts() {
        let app = admin_router();
        for (payload, expected) in [
            (
                json!({"dcc_type":"unity","outcome":"form_opened"}),
                StatusCode::OK,
            ),
            (
                json!({"dcc_type":"unity","outcome":"form_cancelled","project":"private"}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                json!({"dcc_type":"unity","outcome":"ok"}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                json!({"dcc_type":"artist","outcome":"form_cancelled"}),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let req = post_json("/api/connectors/activity", payload, Some([127, 0, 0, 1]));
            assert_eq!(send(app.clone(), req).await.0, expected);
        }
    }

    #[tokio::test]
    async fn pick_path_requires_our_page_and_a_known_connector() {
        let app = admin_router();
        let local = "http://127.0.0.1";
        for (origin, body, expected) in [
            (
                Some("https://example.com"),
                json!({}),
                StatusCode::FORBIDDEN,
            ),
            (None, json!({}), StatusCode::FORBIDDEN),
            (
                Some(local),
                json!({"dcc_type":"unity","mode":"script"}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                Some(local),
                json!({"dcc_type":"unity","mode":"folder","command":"run"}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                Some(local),
                json!({"dcc_type":"unknown","mode":"app"}),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let mut req = post_json("/api/pick-path", body, Some([127, 0, 0, 1]));
            req.headers_mut()
                .insert("host", "127.0.0.1".parse().unwrap());
            if let Some(value) = origin {
                req.headers_mut().insert("origin", value.parse().unwrap());
            }
            assert_eq!(send(app.clone(), req).await.0, expected);
        }
    }

    #[tokio::test]
    async fn pick_path_stops_when_the_gateway_is_yielding() {
        let state = make_admin_state();
        state.gateway.yield_tx.send_replace(true);
        let mut req = post_json(
            "/api/pick-path",
            json!({"dcc_type":"unknown","mode":"folder"}),
            Some([127, 0, 0, 1]),
        );
        req.headers_mut()
            .insert("host", "127.0.0.1".parse().unwrap());
        req.headers_mut()
            .insert("origin", "http://127.0.0.1".parse().unwrap());
        assert_eq!(
            send(build_admin_router(state), req).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn pick_path_preferences_stay_out_of_previews() {
        let dir = tempfile::tempdir().unwrap();
        let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[(
            "MESHY_DCC_DATA_DIR",
            Some(dir.path().to_str().unwrap()),
        )]);
        std::fs::write(
            dir.path().join("ui-prefs.json"),
            br#"{"last_picked_dirs":{"godot:project":"/PrivateProjectPickerCanary"}}"#,
        )
        .unwrap();
        let app = admin_router();
        for (uri, body) in [
            ("/api/report", json!({"summary": "Check connector"})),
            ("/api/telemetry/preview", json!({})),
        ] {
            let mut req = post_json(uri, body, Some([127, 0, 0, 1]));
            if uri.ends_with("/preview") {
                *req.method_mut() = axum::http::Method::GET;
            }
            let (status, preview) = send(app.clone(), req).await;
            assert_eq!(status, StatusCode::OK);
            assert!(!preview.to_string().contains("PrivateProjectPickerCanary"));
        }
    }

    #[tokio::test]
    async fn recent_projects_accept_only_local_requests_from_our_page() {
        let app = admin_router();
        let request = || {
            let mut req = post_json(
                "/api/connectors/custom/projects",
                json!({}),
                Some([127, 0, 0, 1]),
            );
            *req.method_mut() = axum::http::Method::GET;
            req.headers_mut()
                .insert("host", "localhost".parse().unwrap());
            req
        };
        let mut foreign = request();
        foreign
            .headers_mut()
            .insert("origin", "https://example.com".parse().unwrap());
        assert_eq!(send(app.clone(), foreign).await.0, StatusCode::FORBIDDEN);
        let (status, body) = send(app, request()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"dcc_type": "custom", "projects": []}));
    }

    #[tokio::test]
    async fn installs_and_config_writes_refuse_remote_peers() {
        let app = admin_router();
        for (method, uri) in [
            ("POST", "/api/pick-path"),
            ("POST", "/api/connectors/activity"),
            ("GET", "/api/connectors/unity/projects"),
            ("POST", "/api/report"),
            ("POST", "/api/update"),
            ("POST", "/api/skill-library/reload"),
            ("PUT", "/api/settings"),
            ("POST", "/api/skill-paths"),
            ("DELETE", "/api/skill-paths/1"),
            ("PUT", "/api/integrations"),
            ("POST", "/api/integrations/test"),
            ("POST", "/api/marketplace/install"),
            ("POST", "/api/marketplace/uninstall"),
            ("POST", "/api/marketplace/sources"),
            ("POST", "/api/marketplace/update"),
        ] {
            let mut req = post_json(uri, json!({}), Some([192, 168, 1, 9]));
            *req.method_mut() = method.parse().unwrap();
            let (status, body) = send(app.clone(), req).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            assert_eq!(body["error"], "local_only", "{method} {uri}");
        }
        // Reads stay open to remote viewers.
        let (status, _) = body_json(app, "/api/integrations").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn product_connectors_and_install_execute_in_process_without_cli_binary() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let cache_file = dir.path().join("install-catalog.json");
        let missing_cli = dir.path().join("no-such-meshy-dcc");
        let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
            (
                crate::gateway::admin::application::product::CLI_BIN_ENV,
                Some(missing_cli.to_str().unwrap()),
            ),
            ("PATH", Some("")),
            ("MESHY_DCC_DATA_DIR", Some(data_dir.to_str().unwrap())),
            (
                "MESHY_DCC_INSTALL_CACHE",
                Some(cache_file.to_str().unwrap()),
            ),
            (meshy_dcc_ops::connectors::INSTALL_OFFLINE_ENV, Some("true")),
        ]);

        let (status, body) = body_json(admin_router(), "/api/connectors").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body["dcc_types"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "{body}"
        );
        let rows = body["dcc_types"].as_array().unwrap();
        let max = &rows.iter().find(|row| row["dcc_type"] == "3dsmax").unwrap()["adapters"][0];
        assert_eq!(max["supported_platforms"], json!(["windows-x86_64"]));
        if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            assert_eq!(max["catalog_install_available"], true);
            assert!(max.get("unavailable_kind").is_none());
        } else {
            assert_eq!(max["catalog_install_available"], false);
            assert_eq!(max["unavailable_kind"], "unsupported_platform");
        }
        assert!(body["installed"].is_array(), "{body}");
        assert!(body["catalog"].is_object(), "{body}");

        let (status, body) = send(
            admin_router(),
            post_json(
                "/api/connectors/install",
                json!({"dcc_type": "unknown_host_xyz"}),
                Some([127, 0, 0, 1]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "failed", "{body}");
        assert_eq!(body["dcc_type"], "unknown_host_xyz", "{body}");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn connector_routes_honor_offline_env_without_network_requests() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt as _;

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let cache_file = dir.path().join("install-catalog.json");
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let proxy_hits = Arc::clone(&hits);
        let proxy = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                proxy_hits.fetch_add(1, Ordering::SeqCst);
                let _ = stream
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                    .await;
                let _ = stream.shutdown().await;
            }
        });
        let proxy_url = format!("http://{proxy_addr}");

        // Offline mode: both connector list and install skip network refresh
        // completely (0 proxy requests) and accept the local catalog.
        {
            let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
                ("MESHY_DCC_DATA_DIR", Some(data_dir.to_str().unwrap())),
                (
                    "MESHY_DCC_INSTALL_CACHE",
                    Some(cache_file.to_str().unwrap()),
                ),
                ("MESHY_DCC_CATALOG_PATH", None),
                ("HTTPS_PROXY", Some(&proxy_url)),
                ("https_proxy", Some(&proxy_url)),
                ("NO_PROXY", Some("127.0.0.1,localhost,::1")),
                ("no_proxy", Some("127.0.0.1,localhost,::1")),
                (meshy_dcc_ops::connectors::INSTALL_OFFLINE_ENV, Some("true")),
            ]);

            let (status, body) = body_json(admin_router(), "/api/connectors").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["catalog"]["source"], "bundled", "{body}");
            assert_eq!(hits.load(Ordering::SeqCst), 0);

            let (status, body) = send(
                admin_router(),
                post_json(
                    "/api/connectors/install",
                    json!({"dcc_type": "unity"}),
                    Some([127, 0, 0, 1]),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_ne!(
                body["error"]["code"], "INSTALL_CATALOG_UNAVAILABLE",
                "{body}"
            );
            if cfg!(any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(target_os = "windows", target_arch = "x86_64")
            )) {
                assert_eq!(body["error"]["code"], "NO_EXECUTABLE_STEPS", "{body}");
            }
            assert_eq!(hits.load(Ordering::SeqCst), 0);
        }

        // Online mode (`false`): both routes attempt a catalog refresh via the
        // proxy, and install refuses the unverified local fallback at preflight.
        {
            let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
                ("MESHY_DCC_DATA_DIR", Some(data_dir.to_str().unwrap())),
                (
                    "MESHY_DCC_INSTALL_CACHE",
                    Some(cache_file.to_str().unwrap()),
                ),
                ("MESHY_DCC_CATALOG_PATH", None),
                ("HTTPS_PROXY", Some(&proxy_url)),
                ("https_proxy", Some(&proxy_url)),
                ("NO_PROXY", Some("127.0.0.1,localhost,::1")),
                ("no_proxy", Some("127.0.0.1,localhost,::1")),
                (
                    meshy_dcc_ops::connectors::INSTALL_OFFLINE_ENV,
                    Some("false"),
                ),
            ]);

            let (status, body) = body_json(admin_router(), "/api/connectors").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let hits_after_list = hits.load(Ordering::SeqCst);
            assert!(hits_after_list > 0, "expected online catalog check");

            let (status, body) = send(
                admin_router(),
                post_json(
                    "/api/connectors/install",
                    json!({"dcc_type": "unity"}),
                    Some([127, 0, 0, 1]),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if cfg!(any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(target_os = "windows", target_arch = "x86_64")
            )) {
                assert_eq!(
                    body["error"]["code"], "INSTALL_CATALOG_UNAVAILABLE",
                    "{body}"
                );
            }
            assert!(
                hits.load(Ordering::SeqCst) > hits_after_list,
                "expected online install catalog check"
            );
        }

        // Invalid boolean value fails cleanly, matching CLI clap semantics.
        {
            let before_invalid = hits.load(Ordering::SeqCst);
            let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[(
                meshy_dcc_ops::connectors::INSTALL_OFFLINE_ENV,
                Some("maybe"),
            )]);
            let (status, body) = body_json(admin_router(), "/api/connectors").await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
            assert_eq!(body["error"], "connectors_failed");
            let (status, body) = send(
                admin_router(),
                post_json(
                    "/api/connectors/install",
                    json!({"dcc_type": "omniverse"}),
                    Some([127, 0, 0, 1]),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
            assert_eq!(body["error"], "install_failed");
            assert_eq!(hits.load(Ordering::SeqCst), before_invalid);
        }

        proxy.abort();
    }

    #[tokio::test]
    async fn timed_out_connector_install_retains_lock_and_busy_guard_until_worker_finishes() {
        use std::sync::OnceLock;
        use std::time::Duration;

        static TEST_LOCK: OnceLock<Arc<tokio::sync::Mutex<()>>> = OnceLock::new();
        let lock = TEST_LOCK.get_or_init(|| Arc::new(tokio::sync::Mutex::new(())));

        let state = AdminState::new(make_gateway_state());
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel::<()>();

        let report = || meshy_dcc_lifecycle::application::install::InstallExecutionReport {
            catalog: None,
            schema_version: 1,
            status: "completed".into(),
            dcc_type: "blender".into(),
            adapter_version: "0.1.0".into(),
            core_version: meshy_dcc_ops::update::CLI_VERSION.into(),
            stage: "done".into(),
            exit_code: 0,
            steps: Vec::new(),
            rollback: meshy_dcc_lifecycle::application::install::InstallRollbackReport {
                attempted: false,
                status: "not_needed".into(),
                failure_count: 0,
            },
            next_steps: Vec::new(),
            receipt_path: None,
            verify: meshy_dcc_lifecycle::application::install::InstallVerifyReport {
                directly_usable: true,
                failure_stage: None,
                failure_reason: None,
            },
            error: None,
            package_dir: None,
            installs_globally: false,
        };

        let first =
            crate::gateway::admin::application::product::run_connector_install_with_timeout(
                &state,
                lock,
                Duration::from_millis(50),
                meshy_dcc_ops::connectors::usage::Attempt::submitted("blender", false),
                async move {
                    let result = tokio::task::spawn_blocking(move || {
                        let _ = started_tx.send(());
                        let _ = release_rx.recv();
                        Ok(report())
                    })
                    .await
                    .unwrap();
                    let _ = finished_tx.send(());
                    result
                },
            )
            .await;
        assert_eq!(first.status(), StatusCode::GATEWAY_TIMEOUT);
        started_rx.await.unwrap();

        // Worker is still running in the background: both the busy guard and
        // the install mutex must remain held.
        assert_eq!(state.gateway.ingress.pending_admin_writes(), 1);
        let concurrent =
            crate::gateway::admin::application::product::run_connector_install_with_timeout(
                &state,
                lock,
                Duration::from_secs(1),
                meshy_dcc_ops::connectors::usage::Attempt::submitted("blender", false),
                async move { Ok(report()) },
            )
            .await;
        assert_eq!(concurrent.status(), StatusCode::CONFLICT);
        let concurrent_bytes = axum::body::to_bytes(concurrent.into_body(), usize::MAX)
            .await
            .unwrap();
        let concurrent_body: Value = serde_json::from_slice(&concurrent_bytes).unwrap();
        assert_eq!(concurrent_body["error"], "install_in_progress");

        // Let the blocking worker finish; lock and busy guard must both clear.
        release_tx.send(()).unwrap();
        finished_rx.await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while state.gateway.ingress.pending_admin_writes() != 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "busy guard did not release after worker completion"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let next = crate::gateway::admin::application::product::run_connector_install_with_timeout(
            &state,
            lock,
            Duration::from_secs(1),
            meshy_dcc_ops::connectors::usage::Attempt::submitted("blender", false),
            async move { Ok(report()) },
        )
        .await;
        assert_eq!(next.status(), StatusCode::OK);
        assert_eq!(state.gateway.ingress.pending_admin_writes(), 0);
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn product_agents_and_skill_execute_in_process_without_cli_binary() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let claude_config = dir.path().join("claude-config");
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&home).unwrap();
        let home_str = home.to_str().unwrap();
        let claude_str = claude_config.to_str().unwrap();
        let data_str = data_dir.to_str().unwrap();
        let missing_cli = dir.path().join("no-such-meshy-dcc");
        let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
            (
                crate::gateway::admin::application::product::CLI_BIN_ENV,
                Some(missing_cli.to_str().unwrap()),
            ),
            ("PATH", Some("")),
            ("HOME", Some(home_str)),
            ("USERPROFILE", Some(home_str)),
            ("XDG_CONFIG_HOME", Some(home_str)),
            ("CLAUDE_CONFIG_DIR", Some(claude_str)),
            ("MESHY_DCC_DATA_DIR", Some(data_str)),
        ]);

        let (status, body) = body_json(admin_router(), "/api/agents").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["skill"], "meshy-dcc");
        assert_eq!(body["executed"], false);
        assert_eq!(body["failed"], false);
        let targets = body["targets"].as_array().unwrap();
        assert!(
            targets.iter().any(|t| t["agents"]
                .as_array()
                .is_some_and(|agents| agents.iter().any(|a| a["id"] == "claude-code"))),
            "{body}"
        );

        let (status, body) = send(
            admin_router(),
            post_json(
                "/api/agents/skill",
                json!({"agents": ["claude-code"], "remove": false}),
                Some([127, 0, 0, 1]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["executed"], true);
        assert_eq!(body["failed"], false);
        assert_eq!(body["targets"][0]["action"], "install");
        assert_eq!(body["targets"][0]["result"], "done");
        let installed_skill = claude_config
            .join("skills")
            .join("meshy-dcc")
            .join("SKILL.md");
        assert!(installed_skill.is_file());

        let (status, body) = send(
            admin_router(),
            post_json(
                "/api/agents/skill",
                json!({"agents": ["claude-code"], "remove": true}),
                Some([127, 0, 0, 1]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["executed"], true);
        assert_eq!(body["failed"], false);
        assert_eq!(body["targets"][0]["action"], "remove");
        assert_eq!(body["targets"][0]["result"], "done");
        assert!(!installed_skill.exists());

        let (status, body) = send(
            admin_router(),
            post_json(
                "/api/agents/skill",
                json!({"agents": ["unknown_agent_xyz"], "remove": false}),
                Some([127, 0, 0, 1]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_agent");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn report_preview_and_send_execute_in_process_without_cli_binary() {
        use axum::extract::State as AxumState;
        use axum::routing::post;
        use std::sync::Mutex;
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let missing_cli = dir.path().join("no-such-meshy-dcc");
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let intake = Router::new()
            .route(
                "/ok",
                post(
                    |AxumState(log): AxumState<Arc<Mutex<Vec<Value>>>>,
                     axum::Json(payload): axum::Json<Value>| async move {
                        log.lock().unwrap().push(payload);
                        (
                            StatusCode::ACCEPTED,
                            axum::Json(json!({"report_id": "rep-1"})),
                        )
                    },
                ),
            )
            .route(
                "/fail",
                post(|| async {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(json!({"error": "no intake"})),
                    )
                }),
            )
            .with_state(Arc::clone(&received));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, intake).await.unwrap() });

        let gw = make_gateway_state();
        let mut dead =
            meshy_dcc_transport::discovery::types::ServiceEntry::new("maya", "127.0.0.1", 18080);
        dead.display_name = Some("PrivateStudioScene-Hero".into());
        dead.pid = Some(999_999);
        dead.host_pid = Some(999_998);
        dead.last_heartbeat = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        let dead_short: String = dead
            .instance_id
            .simple()
            .to_string()
            .chars()
            .take(8)
            .collect();
        gw.registry.register(dead).unwrap();
        let router = build_admin_router(AdminState::new(gw));

        let report_req = |send: bool| {
            post_json(
                "/api/report",
                json!({"summary": "it broke", "send": send}),
                Some([127, 0, 0, 1]),
            )
        };

        {
            let ok_url = format!("http://{addr}/ok");
            let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
                (
                    crate::gateway::admin::application::product::CLI_BIN_ENV,
                    Some(missing_cli.to_str().unwrap()),
                ),
                ("PATH", Some("")),
                (meshy_dcc_ops::report::REPORT_URL_ENV, Some(&ok_url)),
            ]);

            let (status, body) = send(router.clone(), report_req(false)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["status"], "preview");
            assert!(body["bytes"].as_u64().is_some_and(|n| n > 0));
            assert_eq!(
                body["report"]["schema"],
                meshy_dcc_ops::report::REPORT_SCHEMA
            );
            assert_eq!(body["report"]["source"], "ui");
            assert_eq!(body["report"]["summary"], "it broke");
            assert_eq!(
                body["report"]["environment"]["local"]["inventory"]["dead"],
                json!([{"dcc_type": "maya", "status": "available"}])
            );
            let preview_text = body["report"].to_string();
            assert!(!preview_text.contains("PrivateStudioScene-Hero"));
            assert!(!preview_text.contains(&dead_short));
            assert_eq!(
                body["send_command"],
                json!([
                    "meshy-dcc",
                    "report",
                    "--summary",
                    "it broke",
                    "--source",
                    "ui",
                    "--yes"
                ])
            );

            let (status, body) = send(router.clone(), report_req(true)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["status"], "sent");
            assert_eq!(body["report_id"], "rep-1");
            let sent = received.lock().unwrap();
            assert_eq!(sent.len(), 1);
            let sent_text = sent[0].to_string();
            assert!(!sent_text.contains("PrivateStudioScene-Hero"));
            assert!(!sent_text.contains(&dead_short));
        }

        {
            let fail_url = format!("http://{addr}/fail");
            let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
                (
                    crate::gateway::admin::application::product::CLI_BIN_ENV,
                    Some(missing_cli.to_str().unwrap()),
                ),
                ("PATH", Some("")),
                (meshy_dcc_ops::report::REPORT_URL_ENV, Some(&fail_url)),
            ]);

            let (status, body) = send(router, report_req(true)).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
            assert_eq!(body["status"], "failed");
        }

        server.abort();
    }

    fn write_versioned_binary_stub(
        dir: &std::path::Path,
        file_name: &str,
        banner: &str,
        version: &str,
    ) -> std::path::PathBuf {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let path = dir.join(file_name);
            // Fails loudly on any invocation other than `--version` (or if
            // `MESHY_DCC_LEAVE_STAGED_UPDATE=1` is missing) so tests still
            // prove the gateway never shells out for update staging.
            let script = format!(
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ] && [ \"$MESHY_DCC_LEAVE_STAGED_UPDATE\" = \"1\" ]; then echo \"{banner} {version}\"; exit 0; fi\nexit 99\n"
            );
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }
        #[cfg(windows)]
        {
            let path = dir.join(format!("{file_name}.cmd"));
            let script = format!(
                "@echo off\r\nif not \"%~1\"==\"--version\" exit /b 99\r\nif not \"%MESHY_DCC_LEAVE_STAGED_UPDATE%\"==\"1\" exit /b 98\r\necho {banner} {version}\r\nexit /b 0\r\n"
            );
            std::fs::write(&path, script).unwrap();
            path
        }
    }

    fn write_versioned_cli_stub(
        dir: &std::path::Path,
        name: &str,
        version: &str,
    ) -> std::path::PathBuf {
        write_versioned_binary_stub(dir, name, "meshy-dcc", version)
    }

    /// The test gateway was not started as the standalone service, so a
    /// staged update is reported and the gateway is never stopped.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn update_now_stages_in_process_and_reports_failures() {
        use axum::routing::get;
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let fake_cli =
            write_versioned_cli_stub(dir.path(), "meshy-dcc", meshy_dcc_ops::update::CLI_VERSION);

        let new_cli = b"new cli binary v99".to_vec();
        let good_sha: String = Sha256::digest(&new_cli)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let bad_sha = "0".repeat(64);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let download_url = format!("http://{addr}/cli.bin");
        let good_manifest = json!({
            "meshy-dcc": {
                "version": "99.0.0",
                "url": download_url,
                "sha256": good_sha,
            }
        });
        let bad_manifest = json!({
            "meshy-dcc": {
                "version": "99.0.0",
                "url": download_url,
                "sha256": bad_sha,
            }
        });
        let uptodate_manifest = json!({
            "meshy-dcc": {
                "version": meshy_dcc_ops::update::CLI_VERSION,
            }
        });
        let mock = Router::new()
            .route(
                "/good.json",
                get({
                    let m = good_manifest.clone();
                    move || async move { axum::Json(m) }
                }),
            )
            .route(
                "/bad.json",
                get({
                    let m = bad_manifest.clone();
                    move || async move { axum::Json(m) }
                }),
            )
            .route(
                "/uptodate.json",
                get({
                    let m = uptodate_manifest.clone();
                    move || async move { axum::Json(m) }
                }),
            )
            .route(
                "/cli.bin",
                get({
                    let bytes = new_cli.clone();
                    move || async move { bytes }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let router_with_manifest = |manifest_url: Option<String>, server_version: &str| {
            let mut gw = make_gateway_state();
            gw.update_manifest_url = manifest_url;
            gw.server_version = server_version.to_string();
            build_admin_router(AdminState::new(gw))
        };
        let update = || post_json("/api/update", json!({}), Some([127, 0, 0, 1]));

        let home_str = home.to_str().unwrap();
        let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
            (
                crate::gateway::admin::application::product::CLI_BIN_ENV,
                Some(fake_cli.to_str().unwrap()),
            ),
            (
                crate::gateway::admin::application::product::SERVER_BIN_ENV,
                None,
            ),
            ("HOME", Some(home_str)),
            ("XDG_DATA_HOME", Some(home_str)),
            ("APPDATA", Some(home_str)),
        ]);

        // Unconfigured manifest URL fails cleanly.
        let (status, body) = send(router_with_manifest(None, "0.0.0-test"), update()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["error"], "update_failed");

        // Up-to-date manifest reports up_to_date without staging.
        let (status, body) = send(
            router_with_manifest(
                Some(format!("http://{addr}/uptodate.json")),
                meshy_dcc_ops::update::CLI_VERSION,
            ),
            update(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "up_to_date");

        // Newer release downloads, verifies SHA-256, and stages in-process.
        let (status, body) = send(
            router_with_manifest(Some(format!("http://{addr}/good.json")), "0.0.0-test"),
            update(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "staged");
        assert_eq!(body["target_version"], "99.0.0");
        assert!(meshy_dcc_updater::staged_update_pending(
            meshy_dcc_ops::update::CLI_BINARY_NAME,
            &fake_cli
        ));

        // Checksum mismatch returns 502 update_failed.
        let (status, body) = send(
            router_with_manifest(Some(format!("http://{addr}/bad.json")), "0.0.0-test"),
            update(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["error"], "update_failed");

        server.abort();
    }

    /// Mixed-version install: gateway runs `0.3.0` while its sibling CLI is
    /// still `0.2.9`. Staging records `0.2.9` as the source build version so
    /// the older CLI accepts and applies the stage at next startup.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn update_now_mixed_version_sibling_stages_and_applies_as_older_build() {
        use axum::routing::get;
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let older_cli = write_versioned_cli_stub(dir.path(), "meshy-dcc-old", "0.2.9");
        let catchup_cli = write_versioned_cli_stub(dir.path(), "meshy-dcc-catchup", "0.2.9");

        let upgraded_031 = b"upgraded-cli-0.3.1".to_vec();
        let sha_031: String = Sha256::digest(&upgraded_031)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let upgraded_030 = b"upgraded-cli-0.3.0".to_vec();
        let sha_030: String = Sha256::digest(&upgraded_030)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_031 = json!({
            "meshy-dcc": {
                "version": "0.3.1",
                "url": format!("http://{addr}/cli-031.bin"),
                "sha256": sha_031,
            }
        });
        let manifest_030 = json!({
            "meshy-dcc": {
                "version": "0.3.0",
                "url": format!("http://{addr}/cli-030.bin"),
                "sha256": sha_030,
            }
        });
        let mock = Router::new()
            .route(
                "/m031.json",
                get(move || async move { axum::Json(manifest_031.clone()) }),
            )
            .route(
                "/m030.json",
                get(move || async move { axum::Json(manifest_030.clone()) }),
            )
            .route(
                "/cli-031.bin",
                get({
                    let bytes = upgraded_031.clone();
                    move || async move { bytes }
                }),
            )
            .route(
                "/cli-030.bin",
                get({
                    let bytes = upgraded_030.clone();
                    move || async move { bytes }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let router_with_manifest = |manifest_url: String, adapter_dcc: Option<&str>| {
            let mut gw = make_gateway_state();
            gw.update_manifest_url = Some(manifest_url);
            gw.server_version = "0.3.0".to_string();
            gw.adapter_dcc = adapter_dcc.map(str::to_owned);
            build_admin_router(AdminState::new(gw))
        };
        let home_str = home.to_str().unwrap();

        // Case 1: gateway 0.3.0, sibling CLI 0.2.9, manifest 0.3.1.
        {
            let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
                (
                    crate::gateway::admin::application::product::CLI_BIN_ENV,
                    Some(older_cli.to_str().unwrap()),
                ),
                (
                    crate::gateway::admin::application::product::SERVER_BIN_ENV,
                    None,
                ),
                ("HOME", Some(home_str)),
                ("XDG_DATA_HOME", Some(home_str)),
                ("APPDATA", Some(home_str)),
            ]);
            let (status, body) = send(
                router_with_manifest(format!("http://{addr}/m031.json"), None),
                post_json("/api/update", json!({}), Some([127, 0, 0, 1])),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["status"], "staged");
            assert_eq!(body["update"]["current_version"], "0.2.9");
            assert_eq!(body["update"]["latest_version"], "0.3.1");
            assert_eq!(body["update"]["status"], "staged");

            // Actually load and apply the stage as a 0.2.9 CLI build: previously
            // rejected because source_build_version was stamped with gateway 0.3.0.
            let applied = meshy_dcc_updater::apply_staged_binary_update_for_build(
                meshy_dcc_ops::update::CLI_BINARY_NAME,
                &older_cli,
                "0.2.9",
            )
            .unwrap();
            assert!(applied, "0.2.9 CLI must accept and apply its staged update");
            assert_eq!(std::fs::read(&older_cli).unwrap(), upgraded_031);
        }

        // Case 2: gateway is already 0.3.0 (even when gateway-owned), sibling
        // CLI is 0.2.9, manifest 0.3.0. Top-level status must report `staged`
        // (not falsely `up_to_date` and without restarting the already-0.3.0
        // gateway), and the 0.2.9 CLI must accept and apply the stage.
        {
            let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
                (
                    crate::gateway::admin::application::product::CLI_BIN_ENV,
                    Some(catchup_cli.to_str().unwrap()),
                ),
                (
                    crate::gateway::admin::application::product::SERVER_BIN_ENV,
                    None,
                ),
                ("HOME", Some(home_str)),
                ("XDG_DATA_HOME", Some(home_str)),
                ("APPDATA", Some(home_str)),
            ]);
            let (status, body) = send(
                router_with_manifest(format!("http://{addr}/m030.json"), Some("gateway")),
                post_json("/api/update", json!({}), Some([127, 0, 0, 1])),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["status"], "staged", "{body}");
            assert_eq!(body["target_version"], "0.3.0");
            assert_eq!(body["update"]["current_version"], "0.2.9");
            assert_eq!(body["update"]["latest_version"], "0.3.0");
            assert_eq!(body["update"]["status"], "staged");

            let applied = meshy_dcc_updater::apply_staged_binary_update_for_build(
                meshy_dcc_ops::update::CLI_BINARY_NAME,
                &catchup_cli,
                "0.2.9",
            )
            .unwrap();
            assert!(applied, "0.2.9 CLI must accept catch-up stage to 0.3.0");
            assert_eq!(std::fs::read(&catchup_cli).unwrap(), upgraded_030);
        }

        server.abort();
    }

    /// Mixed-version sibling server: gateway runs `0.3.0` (e.g. `meshy-dcc
    /// gateway`) while its sibling `meshy-dcc-server` is still `0.2.9`. Both
    /// full upgrades (`0.3.1`) and sibling-only catch-up (`0.3.0`) must probe
    /// the sibling server's real installed version, stamp `0.2.9` as its
    /// source build, report top-level `staged`, and apply cleanly as `0.2.9`.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn update_now_mixed_version_sibling_server_stages_and_applies_as_older_build() {
        use axum::routing::get;
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let cli_030 = write_versioned_cli_stub(dir.path(), "meshy-dcc-current", "0.3.0");
        let server_029 = write_versioned_binary_stub(
            dir.path(),
            "meshy-dcc-server-old",
            "meshy-dcc-server",
            "0.2.9",
        );
        let cli_catchup = write_versioned_cli_stub(dir.path(), "meshy-dcc-steady", "0.3.0");
        let server_catchup = write_versioned_binary_stub(
            dir.path(),
            "meshy-dcc-server-catchup",
            "meshy-dcc-server",
            "0.2.9",
        );

        let cli_bytes_031 = b"upgraded-cli-0.3.1".to_vec();
        let srv_bytes_031 = b"upgraded-server-0.3.1".to_vec();
        let srv_bytes_030 = b"upgraded-server-0.3.0".to_vec();
        let sha = |bytes: &[u8]| -> String {
            Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_031 = json!({
            "meshy-dcc": {
                "version": "0.3.1",
                "url": format!("http://{addr}/cli-031.bin"),
                "sha256": sha(&cli_bytes_031),
            },
            "meshy-dcc-server": {
                "version": "0.3.1",
                "url": format!("http://{addr}/srv-031.bin"),
                "sha256": sha(&srv_bytes_031),
            }
        });
        let manifest_030 = json!({
            "meshy-dcc": {
                "version": "0.3.0",
            },
            "meshy-dcc-server": {
                "version": "0.3.0",
                "url": format!("http://{addr}/srv-030.bin"),
                "sha256": sha(&srv_bytes_030),
            }
        });
        let mock = Router::new()
            .route(
                "/m031.json",
                get(move || async move { axum::Json(manifest_031.clone()) }),
            )
            .route(
                "/m030.json",
                get(move || async move { axum::Json(manifest_030.clone()) }),
            )
            .route(
                "/cli-031.bin",
                get({
                    let bytes = cli_bytes_031.clone();
                    move || async move { bytes }
                }),
            )
            .route(
                "/srv-031.bin",
                get({
                    let bytes = srv_bytes_031.clone();
                    move || async move { bytes }
                }),
            )
            .route(
                "/srv-030.bin",
                get({
                    let bytes = srv_bytes_030.clone();
                    move || async move { bytes }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let router_with_manifest = |manifest_url: String, adapter_dcc: Option<&str>| {
            let mut gw = make_gateway_state();
            gw.update_manifest_url = Some(manifest_url);
            gw.server_version = "0.3.0".to_string();
            gw.adapter_dcc = adapter_dcc.map(str::to_owned);
            build_admin_router(AdminState::new(gw))
        };
        let home_str = home.to_str().unwrap();

        // Case 1: CLI 0.3.0 + sibling server 0.2.9, manifest 0.3.1.
        {
            let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
                (
                    crate::gateway::admin::application::product::CLI_BIN_ENV,
                    Some(cli_030.to_str().unwrap()),
                ),
                (
                    crate::gateway::admin::application::product::SERVER_BIN_ENV,
                    Some(server_029.to_str().unwrap()),
                ),
                ("HOME", Some(home_str)),
                ("XDG_DATA_HOME", Some(home_str)),
                ("APPDATA", Some(home_str)),
            ]);
            let (status, body) = send(
                router_with_manifest(format!("http://{addr}/m031.json"), None),
                post_json("/api/update", json!({}), Some([127, 0, 0, 1])),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["status"], "staged", "{body}");
            assert_eq!(body["target_version"], "0.3.1");
            assert_eq!(body["update"]["current_version"], "0.3.0");
            assert_eq!(body["update"]["status"], "staged");
            assert_eq!(body["update"]["server_update"]["current_version"], "0.2.9");
            assert_eq!(body["update"]["server_update"]["latest_version"], "0.3.1");
            assert_eq!(body["update"]["server_update"]["status"], "staged");

            assert!(
                meshy_dcc_updater::apply_staged_binary_update_for_build(
                    meshy_dcc_ops::update::CLI_BINARY_NAME,
                    &cli_030,
                    "0.3.0",
                )
                .unwrap()
            );
            assert_eq!(std::fs::read(&cli_030).unwrap(), cli_bytes_031);

            assert!(
                meshy_dcc_updater::apply_staged_binary_update_for_build(
                    meshy_dcc_ops::update::SERVER_BINARY_NAME,
                    &server_029,
                    "0.2.9",
                )
                .unwrap()
            );
            assert_eq!(std::fs::read(&server_029).unwrap(), srv_bytes_031);
        }

        // Case 2: gateway & CLI already 0.3.0 (gateway-owned), sibling server
        // 0.2.9, manifest 0.3.0 -> must stage sibling server and report `staged`
        // without falsely reporting `up_to_date` or restarting the gateway.
        {
            let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
                (
                    crate::gateway::admin::application::product::CLI_BIN_ENV,
                    Some(cli_catchup.to_str().unwrap()),
                ),
                (
                    crate::gateway::admin::application::product::SERVER_BIN_ENV,
                    Some(server_catchup.to_str().unwrap()),
                ),
                ("HOME", Some(home_str)),
                ("XDG_DATA_HOME", Some(home_str)),
                ("APPDATA", Some(home_str)),
            ]);
            let (status, body) = send(
                router_with_manifest(format!("http://{addr}/m030.json"), Some("gateway")),
                post_json("/api/update", json!({}), Some([127, 0, 0, 1])),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["status"], "staged", "{body}");
            assert_eq!(body["target_version"], "0.3.0");
            assert_eq!(body["update"]["status"], "up-to-date");
            assert_eq!(body["update"]["server_update"]["current_version"], "0.2.9");
            assert_eq!(body["update"]["server_update"]["latest_version"], "0.3.0");
            assert_eq!(body["update"]["server_update"]["status"], "staged");

            assert!(
                meshy_dcc_updater::apply_staged_binary_update_for_build(
                    meshy_dcc_ops::update::SERVER_BINARY_NAME,
                    &server_catchup,
                    "0.2.9",
                )
                .unwrap()
            );
            assert_eq!(std::fs::read(&server_catchup).unwrap(), srv_bytes_030);
        }

        server.abort();
    }

    /// When `MESHY_DCC_SERVER_BIN` points to a server binary outside the CLI's
    /// directory while another unstaged `meshy-dcc-server` sits beside the CLI,
    /// `POST /admin/api/update` must stage the override copy and forward that
    /// exact path to `meshy-dcc gateway restart --gateway-bin <path>`.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn update_now_restart_passes_staged_override_server_bin_over_cli_sibling() {
        check_override_restart(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn update_now_restart_stages_another_installations_linked_server() {
        check_override_restart(true).await;
    }

    #[allow(clippy::await_holding_lock)]
    async fn check_override_restart(linked: bool) {
        use axum::routing::get;
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cli_dir = dir.path().join("cli-dir");
        let override_dir = dir.path().join("override-dir");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cli_dir).unwrap();
        std::fs::create_dir_all(&override_dir).unwrap();

        let capture_tmp = dir.path().join("restart-args.tmp");
        let capture_file = dir.path().join("restart-args.txt");

        let cli_bin = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let path = cli_dir.join("meshy-dcc");
                let script = format!(
                    "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"meshy-dcc 0.3.0\"; exit 0; fi\nprintf '%s\\n' \"$@\" > \"{}\"\nmv \"{}\" \"{}\"\n",
                    capture_tmp.display(),
                    capture_tmp.display(),
                    capture_file.display()
                );
                std::fs::write(&path, script).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
                path
            }
            #[cfg(windows)]
            {
                let path = cli_dir.join("meshy-dcc.cmd");
                let script = format!(
                    "@echo off\r\nif \"%~1\"==\"--version\" goto version\r\ntype nul > \"{}\"\r\n:loop\r\nif \"%~1\"==\"\" goto done\r\necho %~1>> \"{}\"\r\nshift\r\ngoto loop\r\n:done\r\nmove /y \"{}\" \"{}\" >nul\r\nexit /b 0\r\n:version\r\necho meshy-dcc 0.3.0\r\nexit /b 0\r\n",
                    capture_tmp.display(),
                    capture_tmp.display(),
                    capture_tmp.display(),
                    capture_file.display()
                );
                std::fs::write(&path, script).unwrap();
                path
            }
        };

        // Unstaged server copy sitting beside the CLI, plus the override server
        // copy in a separate directory.
        let cli_sibling_server =
            write_versioned_binary_stub(&cli_dir, "meshy-dcc-server", "meshy-dcc-server", "0.3.0");
        let override_server = write_versioned_binary_stub(
            &override_dir,
            "meshy-dcc-server",
            "meshy-dcc-server",
            "0.3.0",
        );

        let override_cli = override_dir.join("meshy-dcc");
        if linked {
            std::fs::hard_link(&override_server, &override_cli).unwrap();
        }
        let cli_bytes = b"upgraded-cli-0.3.1".to_vec();
        let srv_bytes = b"upgraded-server-0.3.1".to_vec();
        let sha = |bytes: &[u8]| -> String {
            Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest = json!({
            "meshy-dcc": {
                "version": "0.3.1",
                "url": format!("http://{addr}/cli.bin"),
                "sha256": sha(&cli_bytes),
            },
            "meshy-dcc-server": {
                "version": "0.3.1",
                "url": format!("http://{addr}/srv.bin"),
                "sha256": sha(&srv_bytes),
            }
        });
        let mock = Router::new()
            .route(
                "/manifest.json",
                get(move || async move { axum::Json(manifest.clone()) }),
            )
            .route(
                "/cli.bin",
                get({
                    let bytes = cli_bytes.clone();
                    move || async move { bytes }
                }),
            )
            .route(
                "/srv.bin",
                get({
                    let bytes = srv_bytes.clone();
                    move || async move { bytes }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let mut gw = make_gateway_state();
        gw.update_manifest_url = Some(format!("http://{addr}/manifest.json"));
        gw.server_version = "0.3.0".to_string();
        gw.adapter_dcc = Some("gateway".to_string());
        let router = build_admin_router(AdminState::new(gw));

        let home_str = home.to_str().unwrap();
        let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[
            (
                crate::gateway::admin::application::product::CLI_BIN_ENV,
                Some(cli_bin.to_str().unwrap()),
            ),
            (
                crate::gateway::admin::application::product::SERVER_BIN_ENV,
                Some(override_server.to_str().unwrap()),
            ),
            ("HOME", Some(home_str)),
            ("XDG_DATA_HOME", Some(home_str)),
            ("APPDATA", Some(home_str)),
        ]);

        let (status, body) = send(
            router,
            post_json("/api/update", json!({}), Some([127, 0, 0, 1])),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["status"], "restarting");
        assert_eq!(body["target_version"], "0.3.1");

        assert!(meshy_dcc_updater::staged_update_pending(
            "meshy-dcc",
            &cli_bin
        ));
        if linked {
            assert!(
                meshy_dcc_updater::apply_staged_binary_update_for_build(
                    "meshy-dcc",
                    &override_server,
                    "0.3.0"
                )
                .unwrap()
            );
            assert_eq!(std::fs::read(&override_cli).unwrap(), cli_bytes);
            assert!(meshy_dcc_updater::is_server_alias(&override_server));
        } else {
            assert!(meshy_dcc_updater::staged_update_pending(
                meshy_dcc_ops::update::SERVER_BINARY_NAME,
                &override_server
            ));
        }
        assert!(!meshy_dcc_updater::staged_update_pending(
            meshy_dcc_ops::update::SERVER_BINARY_NAME,
            &cli_sibling_server
        ));

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !capture_file.is_file() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "detached restart command did not execute in time"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let args: Vec<String> = std::fs::read_to_string(&capture_file)
            .unwrap()
            .lines()
            .map(|line| line.trim().to_string())
            .collect();
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "gateway" && pair[1] == "restart"),
            "expected `gateway restart` in argv: {args:?}"
        );
        let gateway_bin_pos = args
            .iter()
            .position(|arg| arg == "--gateway-bin")
            .unwrap_or_else(|| panic!("expected --gateway-bin in argv: {args:?}"));
        assert_eq!(
            std::path::Path::new(&args[gateway_bin_pos + 1]),
            override_server.as_path(),
            "restart must launch the staged override server, not the unstaged sibling"
        );

        server.abort();
    }
}
