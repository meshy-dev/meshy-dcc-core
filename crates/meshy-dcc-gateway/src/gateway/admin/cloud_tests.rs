//! Tests for cloud OAuth status, Hosted MCP Meshy Library proxy, and pending
//! `meshy-dcc://import` confirmation queue admin endpoints.

#[cfg(all(test, feature = "admin"))]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::Router;
    use axum::body::to_bytes;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use axum::routing::post;
    use axum::{Json, response::IntoResponse};
    use meshy_dcc_cloud::{OAUTH_CLIENT_ID, Region, StoredCredentials, TokenStore};
    use meshy_dcc_transport::discovery::file_registry::FileRegistry;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::sync::{RwLock, broadcast, watch};
    use tower::ServiceExt;

    use crate::gateway::account::AccountConfig as CloudAdminOverrides;
    use crate::gateway::admin::application::router::build_admin_router;
    use crate::gateway::admin::state::AdminState;
    use crate::gateway::import::test_logs::Logs;
    use crate::gateway::state::GatewayState;

    fn make_gateway_state() -> GatewayState {
        let dir = tempfile::tempdir().unwrap();
        let registry = Arc::new(FileRegistry::new(dir.path()).unwrap());
        let (yield_tx, _) = watch::channel(false);
        let (events_tx, _) = broadcast::channel::<String>(8);
        GatewayState {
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
            server_name: "test-gateway".into(),
            server_version: "0.2.4-test".into(),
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
            auth: Arc::new(crate::gateway::security::GatewayAuth::disabled()),
            update_manifest_url: None,
            gateway_persist: false,
            gateway_idle_timeout_secs: 30,
            semantic_search_enabled: false,
            #[cfg(feature = "admin-persist-sqlite")]
            admin_sqlite_lane: None,
        }
    }

    const TICKET: &str = "mdt_BwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSY";

    fn make_admin_state(overrides: CloudAdminOverrides) -> AdminState {
        let state = AdminState::new(make_gateway_state());
        state.account.configure(overrides);
        state
    }

    /// The parameters of a `meshy-dcc://import?v=2` link. It names no
    /// format: Meshy picks one when the ticket is redeemed.
    fn link_import() -> Value {
        json!({
            "dcc_type": "blender",
            "ticket": TICKET,
            "region": "global"
        })
    }

    fn local_peer() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 49152))
    }

    fn remote_peer() -> SocketAddr {
        SocketAddr::from(([192, 168, 1, 20], 49152))
    }

    async fn send_json(
        router: Router,
        peer: SocketAddr,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        let req_body = if let Some(val) = body {
            builder = builder.header("content-type", "application/json");
            axum::body::Body::from(serde_json::to_vec(&val).unwrap())
        } else {
            axum::body::Body::empty()
        };
        let mut req = builder.body(req_body).unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let resp = router.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn cloud_and_pending_import_routes_enforce_local_only() {
        let dir = tempfile::tempdir().unwrap();
        let state = make_admin_state(CloudAdminOverrides {
            token_store_dir: Some(dir.path().to_path_buf()),
            disable_env_api_key: true,
            ..Default::default()
        });
        let router = build_admin_router(state);

        let (status, body) = send_json(
            router.clone(),
            remote_peer(),
            Method::GET,
            "/api/cloud/auth/status",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "local_only");

        let (status, body) = send_json(
            router.clone(),
            remote_peer(),
            Method::POST,
            "/api/pending-imports",
            Some(link_import()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "local_only");

        // A peer on the LAN listener cannot start or resolve an import.
        for (method, uri, body) in import_routes() {
            let (status, body) =
                send_json(router.clone(), remote_peer(), method.clone(), uri, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            assert_eq!(body["error"], "local_only", "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn auth_status_never_leaks_tokens_and_logout_clears_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        let now = meshy_dcc_cloud::token_store::now_unix_secs();
        store
            .save(&StoredCredentials {
                region: Region::Global,
                issuer: "https://auth.meshy.ai".to_string(),
                mcp_resource: "https://mcp.meshy.ai/mcp".to_string(),
                client_id: OAUTH_CLIENT_ID.to_string(),
                access_token: "super-secret-access-token-xyz".to_string(),
                refresh_token: Some("super-secret-refresh-token-abc".to_string()),
                token_type: "Bearer".to_string(),
                scope: Some("mcp".to_string()),
                expires_at: now + 3600,
                generation: 2,
                updated_at: now,
                user_id: None,
                token_endpoint: None,
                sign_in_id: None,
                refresh_failed_at: None,
            })
            .unwrap();

        let state = make_admin_state(CloudAdminOverrides {
            token_store_dir: Some(dir.path().to_path_buf()),
            disable_env_api_key: true,
            ..Default::default()
        });
        let router = build_admin_router(state);

        let (status, body) = send_json(
            router.clone(),
            local_peer(),
            Method::GET,
            "/api/cloud/auth/status",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], true);
        assert_eq!(body["signed_in"], true);
        assert_eq!(body["region"], "global");
        assert_eq!(body["has_refresh_token"], true);
        let serialized = serde_json::to_string(&body).unwrap();
        assert!(!serialized.contains("super-secret-access-token"));
        assert!(!serialized.contains("super-secret-refresh-token"));
        assert!(body.get("store_path").is_none());

        let (status, logout_body) = send_json(
            router.clone(),
            local_peer(),
            Method::POST,
            "/api/cloud/auth/logout",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(logout_body["signed_in"], false);
        assert_eq!(logout_body["cleared"], true);

        let (status, after_body) = send_json(
            router,
            local_peer(),
            Method::GET,
            "/api/cloud/auth/status",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(after_body["signed_in"], false);
    }

    async fn send_from(
        router: Router,
        method: Method,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let req_body = match body {
            Some(val) => {
                builder = builder.header("content-type", "application/json");
                axum::body::Body::from(serde_json::to_vec(&val).unwrap())
            }
            None => axum::body::Body::empty(),
        };
        let mut req = builder.body(req_body).unwrap();
        req.extensions_mut().insert(ConnectInfo(local_peer()));
        let resp = router.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn enabled_admin_state(dir: &std::path::Path) -> AdminState {
        make_admin_state(CloudAdminOverrides {
            token_store_dir: Some(dir.to_path_buf()),
            disable_env_api_key: true,
            ..Default::default()
        })
    }

    /// The routes only the gateway's own pages may call from a browser.
    fn own_page_routes() -> Vec<(Method, &'static str, Option<Value>)> {
        vec![
            (Method::GET, "/api/cloud/library", None),
            (
                Method::POST,
                "/api/cloud/library/resolve-download",
                Some(json!({"task_id": "task-1", "format": "glb", "dcc_type": "blender"})),
            ),
            (Method::POST, "/api/cloud/auth/logout", None),
            (Method::POST, "/api/pending-imports", Some(link_import())),
            (Method::POST, "/api/pending-imports/pending-1/confirm", None),
            (Method::GET, "/api/pending-imports", None),
            (Method::POST, "/api/pending-imports/pending-1/dismiss", None),
            (Method::GET, "/api/cloud/auth/status", None),
            // An unknown region stops before any network call.
            (
                Method::POST,
                "/api/cloud/auth/login",
                Some(json!({"region": "nowhere"})),
            ),
        ]
        .into_iter()
        .chain(import_routes())
        .collect()
    }

    /// The import routes. An accepted request stops at validation or at the
    /// unknown job, before any download.
    fn import_routes() -> Vec<(Method, &'static str, Option<Value>)> {
        vec![
            (Method::GET, "/api/imports/targets", None),
            (Method::POST, "/api/imports/import", Some(json!({}))),
            (Method::GET, "/api/imports/jobs/job-1", None),
            (
                Method::POST,
                "/api/imports/jobs/job-1/resolve",
                Some(json!({"conflict_policy": "close_and_new"})),
            ),
        ]
    }

    #[tokio::test]
    async fn account_and_link_import_routes_refuse_other_local_pages() {
        let dir = tempfile::tempdir().unwrap();
        let router = build_admin_router(enabled_admin_state(dir.path()));
        let host = ("host", "127.0.0.1:19765");
        let refused: Vec<Vec<(&str, &str)>> = vec![
            // Another page on this computer.
            vec![host, ("origin", "http://localhost:3000")],
            vec![host, ("origin", "http://127.0.0.1:5173")],
            vec![host, ("origin", "http://127.0.0.1:19766")],
            vec![host, ("origin", "null")],
            // No Origin, but the browser says it is not this page.
            vec![host, ("sec-fetch-site", "same-site")],
            vec![host, ("sec-fetch-site", "cross-site")],
            vec![host, ("sec-fetch-site", "none")],
            // A name that resolves here only by DNS rebinding.
            vec![
                ("host", "rebind.example:19765"),
                ("origin", "http://rebind.example:19765"),
            ],
            // Two origins.
            vec![
                host,
                ("origin", "http://127.0.0.1:19765"),
                ("origin", "http://localhost:3000"),
            ],
        ];
        for headers in &refused {
            for (method, uri, body) in own_page_routes() {
                let (status, body) =
                    send_from(router.clone(), method.clone(), uri, headers, body).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri} {headers:?}");
                assert_eq!(body["error"], "origin_not_allowed", "{method} {uri}");
            }
        }
    }

    #[tokio::test]
    async fn account_and_link_import_routes_accept_the_gateways_own_page_and_programs() {
        let dir = tempfile::tempdir().unwrap();
        let router = build_admin_router(enabled_admin_state(dir.path()));
        let accepted: Vec<Vec<(&str, &str)>> = vec![
            vec![
                ("host", "127.0.0.1:19765"),
                ("origin", "http://127.0.0.1:19765"),
                ("sec-fetch-site", "same-origin"),
            ],
            vec![
                ("host", "localhost:19765"),
                ("origin", "http://localhost:19765"),
            ],
            vec![("host", "[::1]:19765"), ("origin", "http://[::1]:19765")],
            // A same-origin GET carries no Origin.
            vec![
                ("host", "127.0.0.1:19765"),
                ("sec-fetch-site", "same-origin"),
            ],
            // The CLI.
            vec![("host", "127.0.0.1:19765")],
        ];
        for headers in &accepted {
            for (method, uri, body) in own_page_routes() {
                let has_origin = headers.iter().any(|(name, _)| *name == "origin");
                let from_browser = headers.iter().any(|(name, _)| *name == "sec-fetch-site");
                if from_browser && !has_origin && method != Method::GET {
                    // A same-origin POST always carries Origin.
                    continue;
                }
                let (status, body) =
                    send_from(router.clone(), method.clone(), uri, headers, body).await;
                assert_ne!(
                    body["error"], "origin_not_allowed",
                    "{method} {uri} {headers:?}: {status}"
                );
            }
        }
    }

    #[tokio::test]
    async fn other_local_pages_are_refused_everywhere_without_cors_reflection() {
        let dir = tempfile::tempdir().unwrap();
        let admin = enabled_admin_state(dir.path());
        let app = crate::gateway::router::build_gateway_router_with_admin(
            make_gateway_state(),
            Some(admin),
            "/admin",
        );
        let headers = [
            ("host", "127.0.0.1:19765"),
            ("origin", "http://localhost:3000"),
        ];
        // The tightened gateway-wide guard refuses cross-port loopback origins
        // even on read-only endpoints.
        let (status, body) = send_from(
            app.clone(),
            Method::GET,
            "/admin/api/connectors",
            &headers,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "origin_not_allowed");

        // Neither preflight nor actual requests on account/import routes get
        // CORS reflection or access.
        for (method, uri, body) in own_page_routes() {
            let uri = format!("/admin{uri}");
            let mut preflight = Request::builder()
                .method(Method::OPTIONS)
                .uri(&uri)
                .header("host", "127.0.0.1:19765")
                .header("origin", "http://localhost:3000")
                .header("access-control-request-method", method.as_str())
                .header("access-control-request-headers", "content-type")
                .body(axum::body::Body::empty())
                .unwrap();
            preflight.extensions_mut().insert(ConnectInfo(local_peer()));
            let resp = app.clone().oneshot(preflight).await.unwrap();
            assert!(
                resp.headers().get("access-control-allow-origin").is_none(),
                "preflight {uri} unexpectedly reflected CORS"
            );
            let (status, body) = send_from(app.clone(), method, &uri, &headers, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(body["error"], "origin_not_allowed", "{uri}");
        }
    }

    #[tokio::test]
    async fn the_gateway_allowlists_do_not_open_the_account_routes() {
        use crate::gateway::origin_guard::{ALLOWED_HOSTS_ENV, ALLOWED_ORIGINS_ENV};
        // Names no other test uses, so setting them cannot change another
        // test's outcome.
        let host = "dcc-allowlist.example.test:19765";
        let origin = "http://dcc-allowlist.example.test:3000";
        // SAFETY: only this test sets these variables, and the values affect
        // only requests that name the host above.
        unsafe {
            std::env::set_var(ALLOWED_HOSTS_ENV, "dcc-allowlist.example.test");
            std::env::set_var(ALLOWED_ORIGINS_ENV, origin);
        }
        let dir = tempfile::tempdir().unwrap();
        let app = crate::gateway::router::build_gateway_router_with_admin(
            make_gateway_state(),
            Some(enabled_admin_state(dir.path())),
            "/admin",
        );
        let headers = [("host", host), ("origin", origin)];
        let (guard_status, _) = send_from(
            app.clone(),
            Method::GET,
            "/admin/api/connectors",
            &headers,
            None,
        )
        .await;
        let mut refused = Vec::new();
        for (method, uri, body) in own_page_routes() {
            let uri = format!("/admin{uri}");
            let (status, body) = send_from(app.clone(), method, &uri, &headers, body).await;
            refused.push((uri, status, body["error"].clone()));
        }
        for (method, uri, body) in [
            (
                Method::POST,
                "/admin/api/connectors/install",
                Some(json!({"dcc_type": "blender"})),
            ),
            (
                Method::POST,
                "/admin/api/memory/forget",
                Some(json!({"key": "k"})),
            ),
            (
                Method::POST,
                "/admin/api/instances/11111111/update",
                Some(json!({"apply": true})),
            ),
            (Method::POST, "/v1/experiments", Some(json!({}))),
            (Method::POST, "/v1/recordings/start", Some(json!({}))),
            (Method::GET, "/marketplace/ws", None),
            (
                Method::POST,
                "/mcp",
                Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
            ),
            (
                Method::POST,
                "/v1/call",
                Some(json!({"tool_slug": "blender.scene.list", "arguments": {}})),
            ),
        ] {
            let (status, body) = send_from(app.clone(), method, uri, &headers, body).await;
            refused.push((uri.to_string(), status, body["error"].clone()));
        }
        unsafe {
            std::env::remove_var(ALLOWED_HOSTS_ENV);
            std::env::remove_var(ALLOWED_ORIGINS_ENV);
        }
        // The allowlists let this page past the gateway-wide guard...
        assert_ne!(guard_status, StatusCode::FORBIDDEN);
        // ...but not into the account and link-import routes.
        for (uri, status, error) in refused {
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(error, "origin_not_allowed", "{uri}");
        }
    }

    /// Link imports are local: they work whether or not website imports
    /// (`MESHY_DCC_WEBAPP_IMPORT`, unset here) are on.
    #[tokio::test]
    async fn link_imports_work_while_website_imports_are_off() {
        let dir = tempfile::tempdir().unwrap();
        let router = build_admin_router(make_admin_state(CloudAdminOverrides {
            token_store_dir: Some(dir.path().to_path_buf()),
            disable_env_api_key: true,
            ..Default::default()
        }));
        let (status, queued) = send_json(
            router.clone(),
            local_peer(),
            Method::POST,
            "/api/pending-imports",
            Some(link_import()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{queued}");
        let id = queued["item"]["id"].as_str().unwrap();

        let (status, confirmed) = send_json(
            router,
            local_peer(),
            Method::POST,
            &format!("/api/pending-imports/{id}/confirm"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{confirmed}");
        assert_eq!(confirmed["import_request"]["dcc_type"], "blender");
        assert_eq!(confirmed["import_request"]["ticket"], TICKET);
    }

    #[tokio::test]
    async fn gateway_activity_protects_unconfirmed_link_imports_after_enqueue() {
        use crate::gateway::lifecycle::assert_activity_parity;

        let dir = tempfile::tempdir().unwrap();
        let mut admin = enabled_admin_state(dir.path());
        admin.gateway.registry = Arc::new(FileRegistry::new(dir.path().join("registry")).unwrap());
        let app = crate::gateway::router::build_gateway_router_with_admin(
            admin.gateway.clone(),
            Some(admin),
            "/admin",
        );
        let activity = || assert_activity_parity(&app, false);
        let idle = activity().await;
        assert_eq!(idle["state"], "idle");

        for (action, body) in [
            ("confirm", Some(json!({"mark_confirmed": true}))),
            ("dismiss", None),
        ] {
            let (status, created) = send_json(
                app.clone(),
                local_peer(),
                Method::POST,
                "/admin/api/pending-imports",
                Some(link_import()),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{created}");
            let id = created["item"]["id"].as_str().unwrap();
            let busy = activity().await;
            assert_eq!(busy["pending_admin_writes"], 0);
            assert_eq!(busy["state"], "busy");
            assert_eq!(assert_activity_parity(&app, true).await["state"], "idle");

            let path = format!("/admin/api/pending-imports/{id}/{action}");
            let (status, resolved) =
                send_json(app.clone(), local_peer(), Method::POST, &path, body).await;
            assert_eq!(status, StatusCode::OK, "{resolved}");
            let idle = activity().await;
            assert_eq!(idle["state"], "idle");
        }
    }

    /// The first confirmation starts an attempt with a request ID of its
    /// own, never the link's; a new attempt gets another. Later
    /// confirmations (a second click, a reloaded page) return the current
    /// one. Reopening the link still finds its item by the link's own
    /// request ID. (No page submits these imports: each new attempt comes
    /// after the earlier one's hand-out lapsed.)
    #[tokio::test(start_paused = true)]
    async fn a_new_attempt_keeps_its_request_id_for_later_confirmations() {
        let dir = tempfile::tempdir().unwrap();
        let router = build_admin_router(enabled_admin_state(dir.path()));
        let link = json!({
            "request_id": "link-1",
            "dcc_type": "blender",
            "ticket": TICKET,
            "region": "global",
        });
        let enqueue = || {
            send_json(
                router.clone(),
                local_peer(),
                Method::POST,
                "/api/pending-imports",
                Some(link.clone()),
            )
        };
        let (status, created) = enqueue().await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let uri = format!(
            "/api/pending-imports/{}/confirm",
            created["item"]["id"].as_str().unwrap()
        );
        let confirm =
            |body: Value| send_json(router.clone(), local_peer(), Method::POST, &uri, Some(body));
        let request_id = |answer: &Value| {
            answer["import_request"]["request_id"]
                .as_str()
                .unwrap()
                .to_string()
        };

        let (_, first) = confirm(json!({})).await;
        let first = request_id(&first);
        assert_ne!(first, "link-1");
        let (_, twice) = confirm(json!({})).await;
        assert_eq!(
            request_id(&twice),
            first,
            "a second click is the same attempt"
        );
        tokio::time::advance(crate::gateway::import::SUBMIT_HOLD).await;
        let (status, retried) = confirm(json!({"new_attempt": true})).await;
        assert_eq!(status, StatusCode::OK, "{retried}");
        let retry = request_id(&retried);
        assert_ne!(retry, "link-1");
        assert_ne!(retry, first);
        let (_, again) = confirm(json!({})).await;
        assert_eq!(request_id(&again), retry, "a reloaded page finds the retry");

        let (_, reopened) = enqueue().await;
        assert_eq!(reopened["item"]["id"], created["item"]["id"], "{reopened}");
        assert_eq!(reopened["item"]["request_id"], "link-1");
        let (_, listed) = send_json(
            router.clone(),
            local_peer(),
            Method::GET,
            "/api/pending-imports",
            None,
        )
        .await;
        assert_eq!(listed["items"].as_array().unwrap().len(), 1, "{listed}");
        let (_, after_reopen) = confirm(json!({})).await;
        assert_eq!(request_id(&after_reopen), retry);
        tokio::time::advance(crate::gateway::import::SUBMIT_HOLD).await;
        let (_, another) = confirm(json!({"new_attempt": true})).await;
        assert_ne!(request_id(&another), retry);
    }

    #[tokio::test(start_paused = true)]
    async fn pending_imports_validate_v2_links_and_never_list_the_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let router = build_admin_router(enabled_admin_state(dir.path()));

        // Every required parameter is checked, and no error echoes the ticket.
        let bad_ticket = format!("{TICKET}x");
        for (body, code) in [
            (
                json!({"dcc_type": "blender", "region": "global"}),
                "invalid_ticket",
            ),
            (
                json!({"dcc_type": "blender", "ticket": bad_ticket, "region": "global"}),
                "invalid_ticket",
            ),
            (
                json!({"dcc_type": "blender", "ticket": TICKET}),
                "invalid_region",
            ),
            (
                json!({"dcc_type": "blender", "ticket": TICKET, "region": "us"}),
                "invalid_region",
            ),
            (
                json!({"dcc_type": "blender", "ticket": TICKET, "region": "Global"}),
                "invalid_region",
            ),
            (
                json!({"dcc_type": "_blender", "ticket": TICKET, "region": "global"}),
                "invalid_dcc_type",
            ),
            (
                json!({"dcc_type": "blender", "ticket": TICKET, "region": "global", "name": "../x"}),
                "invalid_name",
            ),
        ] {
            let (status, err_body) = send_json(
                router.clone(),
                local_peer(),
                Method::POST,
                "/api/pending-imports",
                Some(body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(err_body["error"], code, "{body}");
            assert!(!err_body.to_string().contains("mdt_"), "{err_body}");
        }

        // A link without a format is queued. So is one with the parameters
        // earlier links carried, whatever their values: they are dropped.
        for earlier in [
            json!({}),
            json!({
                "format": "zip",
                "conflict_policy": "overwrite_all",
                "instance_id": "x",
                "animation": "maybe"
            }),
        ] {
            let mut link = json!({
                "request_id": format!("req-earlier-{}", earlier.as_object().unwrap().len()),
                "dcc_type": "blender",
                "ticket": TICKET,
                "region": "global"
            });
            link.as_object_mut()
                .unwrap()
                .extend(earlier.as_object().unwrap().clone());
            let (status, queued) = send_json(
                router.clone(),
                local_peer(),
                Method::POST,
                "/api/pending-imports",
                Some(link.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{link}: {queued}");
            let (status, _) = send_json(
                router.clone(),
                local_peer(),
                Method::POST,
                &format!(
                    "/api/pending-imports/{}/dismiss",
                    queued["item"]["id"].as_str().unwrap()
                ),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }

        let (status, created) = send_json(
            router.clone(),
            local_peer(),
            Method::POST,
            "/api/pending-imports",
            Some(json!({
                "request_id": "req-scheme-1",
                "dcc_type": "substance3d_painter",
                "ticket": TICKET,
                "region": "cn",
                "format": "FBX",
                "name": "Hero Mesh",
                "conflict_policy": "close_and_new",
                "instance_id": "inst-from-link",
                "animation": true
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let id = created["item"]["id"].as_str().unwrap().to_string();
        assert_eq!(created["item"]["region"], "cn");
        assert_eq!(created["item"]["name"], "Hero Mesh");
        // The card shows no format: the link's is not the one imported.
        for key in ["format", "conflict_policy", "instance_id", "animation"] {
            assert!(created["item"].get(key).is_none(), "{key}: {created}");
        }
        assert!(created["item"].get("ticket").is_none());
        assert!(!created.to_string().contains(TICKET));

        // Confirmed with the card's defaults, the import asks how to open
        // a project and lets the gateway pick the instance; it sends no
        // format, Meshy picks one when the ticket is redeemed.
        let (status, defaults) = send_json(
            router.clone(),
            local_peer(),
            Method::POST,
            &format!("/api/pending-imports/{id}/confirm"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{defaults}");
        let request = &defaults["import_request"];
        assert_eq!(request["ticket"], TICKET);
        assert_eq!(request["conflict_policy"], "ask", "{request}");
        assert_eq!(request["name"], "Hero Mesh", "{request}");
        for key in ["format", "instance_id", "animation"] {
            assert!(request.get(key).is_none(), "{key}: {request}");
        }
        // The page did not submit it.
        tokio::time::advance(crate::gateway::import::SUBMIT_HOLD).await;

        // The list shows the link without its ticket.
        let (status, list) = send_json(
            router.clone(),
            local_peer(),
            Method::GET,
            "/api/pending-imports",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
        assert_eq!(list["items"][0]["id"], id);
        assert!(!list.to_string().contains(TICKET));
        assert!(!format!("{:?}", list).contains(TICKET));

        // Confirming hands back the import request with the ticket and the
        // current attempt's request ID, never the link's; a new attempt
        // gets another.
        let mut request_ids = Vec::new();
        for new_attempt in [false, false, true] {
            if new_attempt {
                // The page did not submit the earlier attempt.
                tokio::time::advance(crate::gateway::import::SUBMIT_HOLD).await;
            }
            let (status, confirmed) = send_json(
                router.clone(),
                local_peer(),
                Method::POST,
                &format!("/api/pending-imports/{id}/confirm"),
                Some(json!({
                    "instance_id": "inst-9999",
                    "conflict_policy": "import_resource",
                    "auto_launch_confirmed": true,
                    "new_attempt": new_attempt
                })),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let request = &confirmed["import_request"];
            assert_eq!(request["dcc_type"], "substance3d_painter");
            assert_eq!(request["ticket"], TICKET);
            assert!(request.get("format").is_none(), "{request}");
            assert!(request.get("animation").is_none(), "{request}");
            assert_eq!(request["instance_id"], "inst-9999");
            assert_eq!(request["conflict_policy"], "import_resource");
            assert_eq!(request["auto_launch_confirmed"], true);
            assert!(request.get("url").is_none());
            assert_ne!(request["request_id"], "req-scheme-1");
            request_ids.push(request["request_id"].as_str().unwrap().to_string());
        }
        assert_eq!(request_ids[0], request_ids[1]);
        assert_ne!(request_ids[1], request_ids[2]);

        // The page submits the import it was handed: until then the link
        // stays. Never submitted, it is held only a short while.
        let dismiss = format!("/api/pending-imports/{id}/dismiss");
        let (status, held) =
            send_json(router.clone(), local_peer(), Method::POST, &dismiss, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{held}");
        assert_eq!(held["error"], "import_running", "{held}");
        tokio::time::advance(crate::gateway::import::SUBMIT_HOLD).await;

        // Dismiss removes it from the pending list.
        let (status, dismissed) = send_json(
            router.clone(),
            local_peer(),
            Method::POST,
            &format!("/api/pending-imports/{id}/dismiss"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(dismissed["item"]["status"], "dismissed");
        assert!(!dismissed.to_string().contains(TICKET));

        let (status, list_after) = send_json(
            router,
            local_peer(),
            Method::GET,
            "/api/pending-imports",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(list_after["items"].as_array().unwrap().is_empty());
    }

    /// The card tells "not connected", "connect again" and "API key only"
    /// apart from the Meshy account sign-in alone.
    #[tokio::test]
    async fn auth_status_reports_the_reauth_marker() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("auth.json"),
            serde_json::to_vec(&json!({
                "reauth_required": true,
                "region": "cn",
                "generation": 3
            }))
            .unwrap(),
        )
        .unwrap();
        let router = build_admin_router(enabled_admin_state(dir.path()));
        let (status, auth) = send_json(
            router.clone(),
            local_peer(),
            Method::GET,
            "/api/cloud/auth/status",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(auth["signed_in"], false);
        assert_eq!(auth["reauth_required"], true);
        assert_eq!(auth["region"], "cn");

        std::fs::remove_file(dir.path().join("auth.json")).unwrap();
        let (_, auth) = send_json(
            router,
            local_peer(),
            Method::GET,
            "/api/cloud/auth/status",
            None,
        )
        .await;
        assert_eq!(auth["signed_in"], false);
        assert_eq!(auth["reauth_required"], false);
    }

    /// The management page's sign-in and the website's account connection
    /// share one table: a 43-character state, ten minutes, reused per region,
    /// and an authorization URL on the region's website.
    #[tokio::test]
    async fn admin_sign_in_shares_the_gateways_sign_in_table() {
        let dir = tempfile::tempdir().unwrap();
        let state = enabled_admin_state(dir.path());
        let account = state.account.clone();
        let router = build_admin_router(state);
        let login = |region: &str| {
            send_json(
                router.clone(),
                local_peer(),
                Method::POST,
                "/api/cloud/auth/login",
                Some(json!({"region": region})),
            )
        };
        let (status, started) = login("cn").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let url = url::Url::parse(started["authorize_url"].as_str().unwrap()).unwrap();
        assert_eq!(url.host_str(), Some("meshy.cn"));
        assert_eq!(url.path(), "/oauth/authorize");
        let state_param = url
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.into_owned())
            .unwrap();
        assert_eq!(state_param.len(), 43);
        assert!(account.view().link_pending);
        let auth_status = || {
            send_json(
                router.clone(),
                local_peer(),
                Method::GET,
                "/api/cloud/auth/status",
                None,
            )
        };
        let (_, status_body) = auth_status().await;
        assert_eq!(status_body["link_pending"], true, "{status_body}");

        // The website asking for the same region gets the same sign-in.
        let reused = account.start_link(Region::Cn).await.unwrap();
        assert_eq!(reused.params.state, state_param);
        assert!(reused.expires_in > 590);

        let (_, again) = login("cn").await;
        assert_eq!(again["authorize_url"], started["authorize_url"]);

        // Signing out closes it.
        let (status, _) = send_json(
            router.clone(),
            local_peer(),
            Method::POST,
            "/api/cloud/auth/logout",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!account.view().link_pending);
        let (_, status_body) = auth_status().await;
        assert_eq!(status_body["link_pending"], false, "{status_body}");
    }

    /// Hosted MCP's answer to `list_tasks`, held to the tool's published input
    /// schema: any value outside an enum is a tool error, and pictures take
    /// no filter but `all`.
    fn hosted_list_tasks(args: &Value) -> Value {
        let refuse = |message: String| json!({ "isError": true, "content": [{ "type": "text", "text": message }] });
        for (property, allowed) in [
            ("kind", &["models", "images"][..]),
            (
                "filter",
                &["all", "untextured", "textured", "animation"][..],
            ),
        ] {
            if let Some(value) = args[property].as_str()
                && !allowed.contains(&value)
            {
                return refuse(format!(
                    "validating \"arguments\": validating root: validating /properties/{property}: \
                     enum: {value} does not equal any of: [{}]",
                    allowed.join(" ")
                ));
            }
        }
        let kind = args["kind"].as_str().unwrap_or("models");
        let filter = args["filter"].as_str().unwrap_or("all");
        if kind == "images" && filter != "all" {
            return refuse("invalid kind or filter".to_string());
        }
        let items: Vec<Value> = [
            ("task-101", "models", "textured"),
            ("task-102", "models", "untextured"),
            ("task-103", "models", "animation"),
            ("task-201", "images", "picture"),
        ]
        .iter()
        .filter(|(_, of_kind, group)| *of_kind == kind && (filter == "all" || filter == *group))
        .map(|(id, ..)| json!({ "id": id, "status": "SUCCEEDED" }))
        .collect();
        json!({ "structuredContent": { "total": items.len(), "items": items, "page": 1 } })
    }

    /// An admin router signed in to the Hosted MCP that `mock_app` serves at
    /// `/mcp`. Keep the directory: it holds the sign-in.
    async fn signed_in_router(
        mock_app: Router,
    ) -> (Router, tempfile::TempDir, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        let now = meshy_dcc_cloud::token_store::now_unix_secs();
        let mcp_url = format!("http://{addr}/mcp");
        store
            .save(&StoredCredentials {
                region: Region::Global,
                issuer: format!("http://{addr}"),
                mcp_resource: mcp_url.clone(),
                client_id: OAUTH_CLIENT_ID.to_string(),
                access_token: "valid-test-token".to_string(),
                refresh_token: None,
                token_type: "Bearer".to_string(),
                scope: Some("mcp".to_string()),
                expires_at: now + 3600,
                generation: 1,
                updated_at: now,
                user_id: None,
                token_endpoint: None,
                sign_in_id: None,
                refresh_failed_at: None,
            })
            .unwrap();

        let state = make_admin_state(CloudAdminOverrides {
            token_store_dir: Some(dir.path().to_path_buf()),
            mcp_url_override: Some(mcp_url),
            oauth_issuer_override: Some(format!("http://{addr}")),
            disable_env_api_key: true,
            ..Default::default()
        });
        (build_admin_router(state), dir, server)
    }

    async fn library(router: &Router, query: &str) -> (StatusCode, Value) {
        let uri = format!("/api/cloud/library?{query}");
        send_json(router.clone(), local_peer(), Method::GET, &uri, None).await
    }

    #[tokio::test]
    async fn library_filters_are_the_ones_hosted_mcp_takes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_route = calls.clone();
        let mock_app = Router::new().route(
            "/mcp",
            post(move |Json(body): Json<Value>| {
                calls_for_route.fetch_add(1, Ordering::SeqCst);
                async move {
                    let result = hosted_list_tasks(&body["params"]["arguments"]);
                    Json(json!({ "jsonrpc": "2.0", "id": body["id"], "result": result }))
                }
            }),
        );
        let (router, _dir, server) = signed_in_router(mock_app).await;

        for (query, expected) in [
            ("kind=models", &["task-101", "task-102", "task-103"][..]),
            ("kind=models&filter=", &["task-101", "task-102", "task-103"]),
            (
                "kind=models&filter=all",
                &["task-101", "task-102", "task-103"],
            ),
            ("kind=models&filter=textured", &["task-101"]),
            ("filter=untextured", &["task-102"]),
            ("kind=models&filter=animation", &["task-103"]),
            ("kind=images", &["task-201"]),
            ("kind=images&filter=all", &["task-201"]),
        ] {
            let (status, body) = library(&router, query).await;
            assert_eq!(status, StatusCode::OK, "{query}: {body}");
            let ids: Vec<&str> = body["data"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, expected, "{query}");
        }

        // What the server would refuse is refused here, in plain words.
        let served = calls.load(Ordering::SeqCst);
        for (query, says) in [
            ("kind=models&filter=ladder", "'ladder'"),
            ("kind=images&filter=textured", "only models"),
        ] {
            let (status, body) = library(&router, query).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
            assert_eq!(body["error"], "invalid_filter", "{query}");
            let message = body["message"].as_str().unwrap();
            assert!(message.contains(says), "{message}");
            assert!(!message.contains("validating"), "{message}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), served);

        server.abort();
    }

    #[tokio::test]
    async fn a_schema_refusal_from_hosted_mcp_is_not_shown_raw() {
        // A server whose definition no longer lists a filter this build sends.
        let mock_app = Router::new().route(
            "/mcp",
            post(|Json(body): Json<Value>| async move {
                let result = hosted_list_tasks(&json!({ "filter": "retired" }));
                Json(json!({ "jsonrpc": "2.0", "id": body["id"], "result": result }))
            }),
        );
        let (router, _dir, server) = signed_in_router(mock_app).await;

        let (status, body) = library(&router, "kind=models&filter=animation").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"], "cloud_request_refused");
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("Update Meshy DCC Core"), "{message}");
        assert!(!message.contains("/properties/"), "{message}");

        server.abort();
    }

    async fn resolve_download(router: &Router, body: Value) -> (StatusCode, Value) {
        let uri = "/api/cloud/library/resolve-download";
        send_json(router.clone(), local_peer(), Method::POST, uri, Some(body)).await
    }

    #[tokio::test]
    async fn what_meshy_says_when_it_fails_never_reaches_the_page() {
        const CANARY: &str = "TRACE_CANARY_7f3 panic at tasks.go:42 pq: relation tasks failed";
        fn tool_error(text: &str) -> (u16, String) {
            let result = json!({ "isError": true, "content": [{ "type": "text", "text": text }] });
            (
                200,
                json!({ "jsonrpc": "2.0", "id": 1, "result": result }).to_string(),
            )
        }
        fn rpc_error(code: i64) -> (u16, String) {
            let error = json!({ "code": code, "message": CANARY });
            (
                200,
                json!({ "jsonrpc": "2.0", "id": 1, "error": error }).to_string(),
            )
        }

        let answer = Arc::new(parking_lot::Mutex::new((200, String::new())));
        let answer_for_route = answer.clone();
        let mock_app = Router::new().route(
            "/mcp",
            post(move || {
                let (status, body) = answer_for_route.lock().clone();
                async move { (StatusCode::from_u16(status).unwrap(), body) }
            }),
        );
        let (router, _dir, server) = signed_in_router(mock_app).await;
        let download = json!({ "task_id": "task-101", "format": "glb", "dcc_type": "blender" });

        for (says, for_list, for_download) in [
            (
                (500, CANARY.to_string()),
                "cloud_unavailable",
                "cloud_unavailable",
            ),
            (
                (403, CANARY.to_string()),
                "cloud_unavailable",
                "cloud_unavailable",
            ),
            (
                (400, CANARY.to_string()),
                "cloud_request_refused",
                "cloud_request_refused",
            ),
            ((401, CANARY.to_string()), "not_signed_in", "not_signed_in"),
            (
                (429, CANARY.to_string()),
                "cloud_rate_limited",
                "cloud_rate_limited",
            ),
            (
                (200, CANARY.to_string()),
                "cloud_unavailable",
                "cloud_unavailable",
            ),
            (rpc_error(-32603), "cloud_unavailable", "cloud_unavailable"),
            (
                rpc_error(-32602),
                "cloud_request_refused",
                "cloud_request_refused",
            ),
            (tool_error(CANARY), "cloud_unavailable", "download_refused"),
            (
                tool_error("the Meshy service is temporarily unavailable; try again shortly"),
                "cloud_unavailable",
                "cloud_unavailable",
            ),
            (
                tool_error("Task not found."),
                "cloud_unavailable",
                "task_not_found",
            ),
            (
                tool_error("scope_not_granted: this API key lacks the permissions"),
                "api_key_permissions",
                "api_key_permissions",
            ),
            (
                tool_error("this Meshy account is banned"),
                "account_blocked",
                "account_blocked",
            ),
        ] {
            *answer.lock() = says.clone();
            for ((status, body), code) in [
                (library(&router, "kind=models").await, for_list),
                (
                    resolve_download(&router, download.clone()).await,
                    for_download,
                ),
            ] {
                assert!(!status.is_success(), "{says:?}");
                assert_eq!(body["error"], code, "{says:?}: {body}");
                let shown = body.to_string();
                for raw in ["CANARY", "tasks.go", "127.0.0.1", "HTTP status", "-32"] {
                    assert!(!shown.contains(raw), "{raw} in {shown}");
                }
                assert!(!body["message"].as_str().unwrap().is_empty());
            }
        }

        // The log keeps what Meshy said, without links or tokens.
        let (logs, capturing) = Logs::capture();
        *answer.lock() = (
            500,
            format!("{CANARY} Bearer valid-test-token https://assets.meshy.ai/a.glb?sig=SIGNED"),
        );
        library(&router, "kind=models").await;
        drop(capturing);
        let logged = logs.text();
        assert!(logged.contains("TRACE_CANARY_7f3"), "{logged}");
        assert!(!logged.contains("valid-test-token"), "{logged}");
        assert!(!logged.contains("SIGNED"), "{logged}");

        // Nothing listens any more.
        server.abort();
        let _ = server.await;
        let (_, body) = library(&router, "kind=models").await;
        assert_eq!(body["error"], "cloud_unreachable", "{body}");
        assert!(!body.to_string().contains("127.0.0.1"), "{body}");
    }

    #[tokio::test]
    async fn a_page_that_missed_an_account_switch_gets_nothing_of_the_new_account() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Answers with the account the token belongs to.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_route = calls.clone();
        let mock_app = Router::new().route(
            "/mcp",
            post(move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
                calls_for_route.fetch_add(1, Ordering::SeqCst);
                async move {
                    let owner = headers["authorization"].to_str().unwrap()["Bearer ".len()..].to_string();
                    let result = if body["params"]["name"] == "list_tasks" {
                        json!({ "tasks": [{ "id": format!("task-of-{owner}") }] })
                    } else {
                        json!({ "url": "https://assets.meshy.ai/models/1/a.glb?sig=1" })
                    };
                    Json(json!({ "jsonrpc": "2.0", "id": body["id"], "result": { "structuredContent": result } }))
                }
            }),
        );
        let (router, dir, server) = signed_in_router(mock_app).await;
        let store = TokenStore::new(dir.path());
        let session = || async {
            let uri = "/api/cloud/auth/status";
            let (_, body) = send_json(router.clone(), local_peer(), Method::GET, uri, None).await;
            assert_eq!(body["signed_in"], true);
            assert_eq!(body["generation"], 1);
            body["session"].as_str().expect("a session").to_string()
        };

        // Both by the name a sign-in gets, and for credentials stored
        // without one: same generation, same second.
        let first = store.load_credentials().unwrap().unwrap();
        for (names, tokens) in [
            ([None, None], ["account-a", "account-b"]),
            ([Some("name-1"), Some("name-2")], ["account-c", "account-d"]),
        ] {
            let sign_in = |i: usize| StoredCredentials {
                access_token: tokens[i].to_string(),
                sign_in_id: names[i].map(str::to_string),
                ..first.clone()
            };
            store.clear().await.unwrap();
            store.save(&sign_in(0)).unwrap();
            let before = session().await;
            assert_eq!(
                session().await,
                before,
                "the same sign-in keeps its session"
            );
            let (status, body) = library(&router, &format!("kind=models&session={before}")).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                body["data"]["tasks"][0]["id"],
                format!("task-of-{}", tokens[0])
            );

            // Another account signs in from a terminal: the file goes and
            // comes back, and the generation is one again.
            store.clear().await.unwrap();
            store.save(&sign_in(1)).unwrap();
            let served = calls.load(Ordering::SeqCst);
            let (status, body) = library(&router, &format!("kind=models&session={before}")).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"], "account_changed");
            let send = json!({
                "task_id": "task-1", "format": "glb", "dcc_type": "blender", "session": before
            });
            let (status, body) = resolve_download(&router, send).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"], "account_changed");
            assert_eq!(calls.load(Ordering::SeqCst), served, "Meshy was not asked");

            let after = session().await;
            assert_ne!(after, before);
            for secret in tokens.iter().chain(names.iter().flatten()) {
                assert!(!after.contains(secret) && !before.contains(secret));
            }
            let (_, body) = library(&router, &format!("kind=models&session={after}")).await;
            assert_eq!(
                body["data"]["tasks"][0]["id"],
                format!("task-of-{}", tokens[1])
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn cloud_library_and_resolve_download_proxy_hosted_mcp_and_validate_cdn() {
        async fn mock_mcp(Json(body): Json<Value>) -> impl IntoResponse {
            let name = body["params"]["name"].as_str().unwrap_or_default();
            match name {
                "list_tasks" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": hosted_list_tasks(&body["params"]["arguments"])
                })),
                "download_model" => {
                    let task_id = body["params"]["arguments"]["task_id"]
                        .as_str()
                        .unwrap_or("");
                    let url = if task_id == "task-evil" {
                        "https://evil.example/bad.glb"
                    } else {
                        "https://assets.meshy.ai/models/101/helmet.glb?sig=signed"
                    };
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": {
                            "structuredContent": {
                                "url": url,
                                "format": body["params"]["arguments"]["format"]
                            }
                        }
                    }))
                }
                _ => Json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "error": { "code": -32601, "message": "method not found" }
                })),
            }
        }

        let mock_app = Router::new().route("/mcp", post(mock_mcp));
        let (router, _dir, server) = signed_in_router(mock_app).await;

        // Library listing returns Hosted MCP items.
        let (status, lib) = send_json(
            router.clone(),
            local_peer(),
            Method::GET,
            "/api/cloud/library?kind=models&page=1&page_size=20",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(lib["ok"], true);
        assert_eq!(lib["data"]["items"][0]["id"], "task-101");

        // Resolve download returns allowlisted CDN URL.
        let (status, resolved) = send_json(
            router.clone(),
            local_peer(),
            Method::POST,
            "/api/cloud/library/resolve-download",
            Some(json!({
                "task_id": "task-101",
                "format": "glb",
                "dcc_type": "blender"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            resolved["url"],
            "https://assets.meshy.ai/models/101/helmet.glb?sig=signed"
        );

        // Non-allowlisted URL from Hosted MCP is rejected.
        let (status, bad) = send_json(
            router,
            local_peer(),
            Method::POST,
            "/api/cloud/library/resolve-download",
            Some(json!({
                "task_id": "task-evil",
                "format": "glb",
                "dcc_type": "blender"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(bad["error"], "disallowed_download_url");

        server.abort();
    }

    #[tokio::test]
    async fn library_renews_an_expired_session_and_reports_a_failed_renewal_as_signed_out() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // The token endpoint renews once, then answers invalid_grant as it
        // does for an expired or revoked refresh token.
        let renew = Arc::new(AtomicBool::new(true));
        let renew_for_route = renew.clone();
        let mock_app = Router::new()
            .route(
                "/openapi/oauth/token",
                post(move || {
                    let renew = renew_for_route.clone();
                    async move {
                        if renew.load(Ordering::SeqCst) {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "access_token": "renewed-token",
                                    "refresh_token": "refresh-2",
                                    "token_type": "Bearer",
                                    "expires_in": 3600
                                })),
                            )
                        } else {
                            (
                                StatusCode::BAD_REQUEST,
                                Json(json!({
                                    "error": "invalid_grant",
                                    "error_description": "refresh token expired"
                                })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/mcp",
                post(|Json(body): Json<Value>| async move {
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": { "structuredContent": { "items": [], "page": 1 } }
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        let mcp_url = format!("http://{addr}/mcp");
        let expired = |generation: u64| {
            let now = meshy_dcc_cloud::token_store::now_unix_secs();
            StoredCredentials {
                region: Region::Global,
                issuer: format!("http://{addr}"),
                mcp_resource: mcp_url.clone(),
                client_id: OAUTH_CLIENT_ID.to_string(),
                access_token: "expired-token".to_string(),
                refresh_token: Some("refresh-1".to_string()),
                token_type: "Bearer".to_string(),
                scope: Some("mcp".to_string()),
                expires_at: now - 600,
                generation,
                updated_at: now - 4200,
                user_id: None,
                token_endpoint: None,
                sign_in_id: None,
                refresh_failed_at: None,
            }
        };
        store.save(&expired(1)).unwrap();

        let router = build_admin_router(make_admin_state(CloudAdminOverrides {
            token_store_dir: Some(dir.path().to_path_buf()),
            mcp_url_override: Some(mcp_url.clone()),
            oauth_issuer_override: Some(format!("http://{addr}")),
            disable_env_api_key: true,
            ..Default::default()
        }));
        let library = "/api/cloud/library?kind=models&page=1&page_size=20";

        // Expired access token with a refresh token: the status still says
        // signed in, and a library call renews the session.
        let (_, auth) = send_json(
            router.clone(),
            local_peer(),
            Method::GET,
            "/api/cloud/auth/status",
            None,
        )
        .await;
        assert_eq!(auth["signed_in"], true);
        assert_eq!(auth["expired"], true);
        assert_eq!(auth["has_refresh_token"], true);
        // Stored without a name for the sign-in, which the renewal gives it:
        // still the same session, so the call the page tied to it goes on.
        let session = auth["session"].as_str().unwrap();
        let of_session = format!("{library}&session={session}");
        let get = |uri: String| {
            let router = router.clone();
            async move { send_json(router, local_peer(), Method::GET, &uri, None).await }
        };
        let (status, body) = get(of_session.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let renewed = store.load_credentials().unwrap().unwrap();
        assert_eq!(renewed.access_token, "renewed-token");
        assert!(!renewed.sign_in_id.unwrap().contains("expired-token"));
        let (_, auth) = get("/api/cloud/auth/status".to_string()).await;
        assert_eq!(auth["session"], session);

        // Another account's sign-in that needs renewing too is refused.
        let mut other = expired(1);
        other.access_token = "expired-token-of-another".to_string();
        store.save(&other).unwrap();
        let (status, body) = get(of_session).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // A renewal the server refuses reads as signed out, so the page
        // offers sign-in instead of a generic error.
        renew.store(false, Ordering::SeqCst);
        store.save(&expired(3)).unwrap();
        let (status, body) =
            send_json(router.clone(), local_peer(), Method::GET, library, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "not_signed_in");
        // The refused credentials are replaced by the reauth marker, so
        // every view agrees and the card offers to connect again.
        assert!(matches!(
            store.load().unwrap(),
            Some(meshy_dcc_cloud::StoredAuth::ReauthRequired(_))
        ));
        let (_, auth) = send_json(
            router,
            local_peer(),
            Method::GET,
            "/api/cloud/auth/status",
            None,
        )
        .await;
        assert_eq!(auth["signed_in"], false);
        assert_eq!(auth["reauth_required"], true);

        server.abort();
    }

    async fn send_raw(
        router: Router,
        method: Method,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let req_body = match body {
            Some(val) => {
                builder = builder.header("content-type", "application/json");
                axum::body::Body::from(serde_json::to_vec(&val).unwrap())
            }
            None => axum::body::Body::empty(),
        };
        let mut req = builder.body(req_body).unwrap();
        req.extensions_mut().insert(ConnectInfo(local_peer()));
        let resp = router.oneshot(req).await.unwrap();
        let status = resp.status();
        let resp_headers = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            resp_headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Every newly `own_page_only`-protected route across admin local writes,
    /// memory/experiments/recordings/instance updates, marketplace WebSocket,
    /// and gateway MCP/REST mutation routes refuses cross-port loopback origins
    /// and cross-site/same-site browser requests without Origin, while allowing
    /// non-browser CLI/adapter requests through.
    #[tokio::test]
    async fn unified_own_page_only_protects_admin_ws_mcp_and_v1_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let admin = enabled_admin_state(dir.path());
        let app = crate::gateway::router::build_gateway_router_with_admin(
            make_gateway_state(),
            Some(admin),
            "/admin",
        );

        let protected_routes: Vec<(Method, &str, Option<Value>)> = vec![
            // Admin local_changes routes
            (
                Method::POST,
                "/admin/api/connectors/install",
                Some(json!({"dcc_type": "blender"})),
            ),
            (
                Method::POST,
                "/admin/api/agents/skill",
                Some(json!({"agents": ["cursor"]})),
            ),
            (
                Method::POST,
                "/admin/api/report",
                Some(json!({"summary": "test"})),
            ),
            (Method::POST, "/admin/api/update", None),
            (
                Method::PUT,
                "/admin/api/settings",
                Some(json!({"update_check": true})),
            ),
            (Method::GET, "/admin/api/telemetry/preview", None),
            (Method::POST, "/admin/api/skill-library/reload", None),
            (
                Method::POST,
                "/admin/api/skill-paths",
                Some(json!({"path": "/nonexistent"})),
            ),
            (Method::DELETE, "/admin/api/skill-paths/id-1", None),
            (Method::PUT, "/admin/api/integrations", Some(json!({}))),
            (
                Method::POST,
                "/admin/api/integrations/test",
                Some(json!({})),
            ),
            (
                Method::POST,
                "/admin/api/marketplace/install",
                Some(json!({"name": "pkg"})),
            ),
            (
                Method::POST,
                "/admin/api/marketplace/uninstall",
                Some(json!({"name": "pkg"})),
            ),
            (
                Method::POST,
                "/admin/api/marketplace/sources",
                Some(json!({"url": "https://example.test/index.json"})),
            ),
            (
                Method::POST,
                "/admin/api/marketplace/update",
                Some(json!({})),
            ),
            // Additional admin & debug write/sensitive routes
            (
                Method::POST,
                "/admin/api/memory/forget",
                Some(json!({"key": "k"})),
            ),
            (
                Method::POST,
                "/admin/api/instances/11111111/update",
                Some(json!({"apply": true})),
            ),
            (Method::POST, "/v1/experiments", Some(json!({}))),
            (Method::POST, "/v1/experiments/exp-1/runs", Some(json!({}))),
            (
                Method::POST,
                "/v1/experiments/exp-1/judge-results",
                Some(json!({})),
            ),
            (Method::POST, "/v1/recordings/start", Some(json!({}))),
            (Method::POST, "/v1/recordings/stop", Some(json!({}))),
            (Method::POST, "/v1/recordings/review", Some(json!({}))),
            (Method::POST, "/v1/recordings/compile", Some(json!({}))),
            (
                Method::POST,
                "/v1/recordings/replay/validate",
                Some(json!({})),
            ),
            (Method::GET, "/v1/recordings/rec-1", None),
            // Marketplace WebSocket
            (Method::GET, "/marketplace/ws", None),
            // Core gateway MCP & REST execution/mutation routes
            (
                Method::POST,
                "/mcp",
                Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
            ),
            (Method::GET, "/mcp", None),
            (
                Method::POST,
                "/mcp/11111111",
                Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
            ),
            (
                Method::POST,
                "/mcp/dcc/blender",
                Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
            ),
            (Method::POST, "/gateway/yield", Some(json!({}))),
            (
                Method::POST,
                "/v1/call",
                Some(json!({"tool_slug": "blender.scene.list", "arguments": {}})),
            ),
            (Method::POST, "/v1/call_batch", Some(json!({"calls": []}))),
            (
                Method::POST,
                "/v1/dcc/blender/instances/11111111/call",
                Some(json!({"backend_tool": "scene.list", "arguments": {}})),
            ),
            (
                Method::POST,
                "/v1/dcc/blender/instances/11111111/stop",
                Some(json!({})),
            ),
            (
                Method::POST,
                "/v1/load_skill",
                Some(json!({"skill_name": "test"})),
            ),
            (
                Method::POST,
                "/v1/unload_skill",
                Some(json!({"skill_name": "test"})),
            ),
            (Method::POST, "/v1/instances/register", Some(json!({}))),
            (Method::POST, "/v1/instances/heartbeat", Some(json!({}))),
            (Method::POST, "/v1/instances/deregister", Some(json!({}))),
            (Method::POST, "/v1/feedback", Some(json!({}))),
        ];

        let blocked_header_sets: Vec<(&str, Vec<(&str, &str)>)> = vec![
            (
                "cross-port localhost:3000",
                vec![
                    ("host", "127.0.0.1:19765"),
                    ("origin", "http://localhost:3000"),
                ],
            ),
            (
                "no origin + cross-site",
                vec![
                    ("host", "127.0.0.1:19765"),
                    ("sec-fetch-site", "cross-site"),
                ],
            ),
            (
                "no origin + same-site",
                vec![("host", "127.0.0.1:19765"), ("sec-fetch-site", "same-site")],
            ),
            (
                "no origin + none (own_page_only blocks address-bar navigation on mutations)",
                vec![("host", "127.0.0.1:19765"), ("sec-fetch-site", "none")],
            ),
        ];

        for (label, headers) in &blocked_header_sets {
            for (method, uri, body) in &protected_routes {
                let (status, resp_headers, resp_body) =
                    send_raw(app.clone(), method.clone(), uri, headers, body.clone()).await;
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "{label}: {method} {uri} -> {resp_body}"
                );
                assert_eq!(
                    resp_body["error"], "origin_not_allowed",
                    "{label}: {method} {uri}"
                );
                assert!(
                    resp_headers.get("access-control-allow-origin").is_none(),
                    "{label}: {method} {uri} must not reflect CORS headers"
                );
            }
        }

        // Read-only admin routes also reject missing Origin + cross-site/same-site
        // without reflecting CORS headers.
        for site in ["cross-site", "same-site", "", "unknown"] {
            let headers = [("host", "127.0.0.1:19765"), ("sec-fetch-site", site)];
            for uri in ["/admin/api/health", "/admin/api/instances", "/health"] {
                let (status, resp_headers, resp_body) =
                    send_raw(app.clone(), Method::GET, uri, &headers, None).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{site} {uri}");
                assert_eq!(resp_body["error"], "origin_not_allowed", "{site} {uri}");
                assert!(
                    resp_headers.get("access-control-allow-origin").is_none(),
                    "{site} {uri}"
                );
            }
        }

        // Non-browser CLI/adapter requests (no Origin, no Sec-Fetch-Site)
        // continue to pass through to /mcp, /v1/call, and /admin/api/*.
        let cli_headers = [("host", "127.0.0.1:19765")];
        for (method, uri, body) in [
            (Method::GET, "/admin/api/health", None),
            (Method::GET, "/admin/api/telemetry/preview", None),
            (
                Method::POST,
                "/mcp",
                Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
            ),
            (
                Method::POST,
                "/v1/call",
                Some(json!({"tool_slug": "blender.scene.list", "arguments": {}})),
            ),
            (Method::POST, "/v1/experiments", Some(json!({}))),
        ] {
            let (status, _, resp_body) =
                send_raw(app.clone(), method.clone(), uri, &cli_headers, body).await;
            assert_ne!(
                resp_body["error"], "origin_not_allowed",
                "CLI request blocked on {method} {uri} ({status})"
            );
            assert_ne!(
                status,
                StatusCode::FORBIDDEN,
                "CLI request got 403 on {method} {uri}: {resp_body}"
            );
        }

        // Gateway's own page (same-origin loopback) passes own_page_only on
        // mutation endpoints.
        let own_page_headers = [
            ("host", "127.0.0.1:19765"),
            ("origin", "http://127.0.0.1:19765"),
            ("sec-fetch-site", "same-origin"),
        ];
        for (method, uri, body) in [
            (Method::GET, "/admin/api/telemetry/preview", None),
            (
                Method::POST,
                "/mcp",
                Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
            ),
            (
                Method::POST,
                "/v1/call",
                Some(json!({"tool_slug": "blender.scene.list", "arguments": {}})),
            ),
        ] {
            let (status, _, resp_body) =
                send_raw(app.clone(), method.clone(), uri, &own_page_headers, body).await;
            assert_ne!(
                status,
                StatusCode::FORBIDDEN,
                "own page blocked on {method} {uri}: {resp_body}"
            );
        }
    }

    /// A same-origin LAN dashboard can run read-only instance update checks
    /// (`apply: false`), while `apply: true` stays restricted to the gateway's
    /// own loopback page and cross-origin/cross-port requests are still blocked.
    #[tokio::test]
    async fn lan_dashboard_can_check_instance_updates_but_cannot_apply() {
        let dir = tempfile::tempdir().unwrap();
        let gs = make_gateway_state();
        let mut entry =
            meshy_dcc_transport::discovery::types::ServiceEntry::new("maya", "127.0.0.1", 18812);
        entry.version = Some("0.3.0".to_string());
        entry
            .metadata
            .insert("server_version".to_string(), "0.3.0".to_string());
        let instance_id = entry.instance_id.to_string();
        gs.registry.register(entry).unwrap();

        let admin = AdminState::new(gs.clone());
        admin.account.configure(CloudAdminOverrides {
            token_store_dir: Some(dir.path().to_path_buf()),
            disable_env_api_key: true,
            ..Default::default()
        });
        let app =
            crate::gateway::router::build_gateway_router_with_admin(gs, Some(admin), "/admin");
        let uri = format!("/admin/api/instances/{instance_id}/update");

        let send_as = |peer: SocketAddr, headers: &[(&str, &str)], body: Value| {
            let mut builder = Request::builder()
                .method(Method::POST)
                .uri(&uri)
                .header("content-type", "application/json");
            for (name, value) in headers {
                builder = builder.header(*name, *value);
            }
            let mut req = builder
                .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            let app = app.clone();
            async move {
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                )
            }
        };

        let lan_headers = [
            ("host", "192.168.1.20:19765"),
            ("origin", "http://192.168.1.20:19765"),
            ("sec-fetch-site", "same-origin"),
        ];

        // Read-only check (`apply: false` or omitted) from a same-origin LAN page
        // reaches the handler (not blocked with 403).
        for body in [json!({"apply": false}), json!({})] {
            let (status, resp_body) = send_as(remote_peer(), &lan_headers, body).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{resp_body}");
            assert_eq!(resp_body["error"], "update_manifest_url_not_configured");
        }

        // Applying/staging (`apply: true`) from a LAN page is refused with 403.
        let (status, resp_body) =
            send_as(remote_peer(), &lan_headers, json!({"apply": true})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{resp_body}");
        assert_eq!(resp_body["error"], "origin_not_allowed");

        // Cross-port loopback and cross-site without Origin are still blocked
        // even for read-only `apply: false`.
        for bad_headers in [
            vec![
                ("host", "127.0.0.1:19765"),
                ("origin", "http://localhost:3000"),
            ],
            vec![
                ("host", "127.0.0.1:19765"),
                ("sec-fetch-site", "cross-site"),
            ],
        ] {
            let (status, resp_body) =
                send_as(local_peer(), &bad_headers, json!({"apply": false})).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{bad_headers:?} {resp_body}");
            assert_eq!(resp_body["error"], "origin_not_allowed");
        }
    }
}
