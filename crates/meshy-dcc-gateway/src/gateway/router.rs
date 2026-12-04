//! Gateway axum router builder.

use axum::{Extension, Router, middleware, routing};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

use super::caller_attribution::caller_attribution_middleware;
#[cfg(feature = "admin")]
use super::handlers::{MarketplaceWsState, handle_marketplace_ws};
use super::handlers::{
    handle_gateway_get, handle_gateway_mcp, handle_gateway_yield, handle_health, handle_instances,
    handle_proxy_dcc, handle_proxy_instance, handle_v1_call, handle_v1_call_batch,
    handle_v1_context, handle_v1_dcc_instance_call, handle_v1_dcc_instance_describe,
    handle_v1_dcc_instance_stop, handle_v1_describe, handle_v1_describe_path, handle_v1_docs,
    handle_v1_feedback, handle_v1_healthz, handle_v1_instance_context,
    handle_v1_instances_deregister, handle_v1_instances_heartbeat, handle_v1_instances_register,
    handle_v1_list_skills, handle_v1_load_skill, handle_v1_openapi, handle_v1_readyz,
    handle_v1_search, handle_v1_skills, handle_v1_unload_skill, handle_v1_update_check,
    handle_v1_update_download,
};
use super::http_limits::rate_limit_middleware;
use super::origin_guard::{cors_layer, origin_guard};
use super::state::GatewayState;

/// Build the gateway `Router` with all discovery, SSE, REST, and proxy routes.
///
/// Routes:
/// - `GET  /health`             — liveness probe
/// - `GET  /instances`          — list all live instances (legacy alias)
/// - `GET  /mcp`                — SSE stream for MCP push notifications (Streamable HTTP spec)
/// - `POST /mcp`                — gateway MCP endpoint (meta-tools + Resources API)
/// - `POST /mcp/{instance_id}`  — proxy to a specific instance
/// - `POST /mcp/dcc/{dcc_type}` — proxy to the best instance of a type
/// - `POST /gateway/yield`      — ask this gateway to yield to a newer version
///
/// Dynamic-capability REST API (#654, introduced by #657):
/// - `GET  /v1/instances` — same payload as `/instances`
/// - `GET  /v1/instances/{instance_id}/context` — live performance, scene, and loaded skills
/// - `POST /v1/instances/register` — register a remote DCC instance by MCP URL
/// - `POST /v1/instances/heartbeat` — refresh a remote registration TTL
/// - `POST /v1/instances/deregister` — remove a remote registration
/// - `GET  /v1/context` — aggregate snapshot plus `instances` (live rows, same shape as `/v1/instances`)
/// - `POST /v1/search`    — keyword + filter search over the capability index
/// - `POST /v1/describe`  — resolve one capability slug
/// - `POST /v1/call`      — invoke a backend action by slug
/// - `POST /v1/dcc/{dcc_type}/instances/{instance_id}/call` — same routing as `/v1/call`, but
///   `dcc_type` + `instance_id` (UUID or ≥4-char hex prefix) come from the path and the JSON
///   body carries `backend_tool` (+ optional `arguments` / `meta`) instead of a dotted `tool_slug`
/// - `GET /v1/dcc/{dcc_type}/instances/{instance_id}/describe?backend_tool=...` — same payload as
///   `GET /v1/tools/{slug}` after composing the dotted `tool_slug` (aliases `tool`, `action` query keys)
/// - `POST /v1/dcc/{dcc_type}/instances/{instance_id}/stop` — guarded safe-stop callback for
///   test-owned instances that advertise `safe_stop_url` metadata
/// - `POST /v1/call_batch` — ordered multi-invocation (same contract as MCP `call_tools`)
///
/// Admin UI (#772, `admin` feature):
/// - `GET  /admin`              — HTML dashboard
/// - `GET  /admin/api/*`        — JSON API endpoints
pub fn build_gateway_router(mut state: GatewayState) -> Router {
    state.debug_routes_enabled = false;
    let webapp_state = super::webapp::WebappState::from_gateway(state.clone());
    build_gateway_router_with_webapp(state, webapp_state)
}

/// Build the gateway router with an explicit [`super::webapp::WebappState`]
/// while preserving strict origin isolation between core routes and `/webapp/v1/*`.
pub fn build_gateway_router_with_webapp(
    mut state: GatewayState,
    webapp_state: super::webapp::WebappState,
) -> Router {
    state.debug_routes_enabled = false;
    let ingress = state.ingress.clone();
    let body_max_bytes = ingress.limits().body_max_bytes;
    let rate_limit_enabled = ingress.limits().rate_limit_per_minute_per_ip > 0;
    let mut r = build_base_router(state, activity_route(&webapp_state));
    r = r.layer(RequestBodyLimitLayer::new(body_max_bytes));
    r = r.layer(middleware::from_fn_with_state(
        ingress.clone(),
        caller_attribution_middleware,
    ));
    if rate_limit_enabled {
        r = r.layer(middleware::from_fn_with_state(
            ingress.clone(),
            rate_limit_middleware,
        ));
    }
    let core_router = r
        .layer(middleware::from_fn(origin_guard))
        .layer(cors_layer());

    let mut webapp_router = super::webapp::build_webapp_subrouter(webapp_state, body_max_bytes);
    if rate_limit_enabled {
        webapp_router = webapp_router.layer(middleware::from_fn_with_state(
            ingress,
            rate_limit_middleware,
        ));
    }

    core_router
        .nest("/webapp/v1", webapp_router)
        .layer(TraceLayer::new_for_http())
}

/// Build the gateway router, optionally attaching the admin UI sub-router.
///
/// When `admin_state` is `Some`, the admin routes are mounted at `admin_path`.
/// This is called from `start_gateway_tasks` when `admin_enabled = true` and
/// the `admin` feature is compiled in.
pub fn build_gateway_router_with_admin(
    state: GatewayState,
    #[cfg(feature = "admin")] admin_state: Option<super::admin::state::AdminState>,
    #[cfg(feature = "admin")] admin_path: &str,
) -> Router {
    #[cfg(feature = "admin")]
    let mut state = state;
    #[cfg(feature = "admin")]
    {
        state.debug_routes_enabled = admin_state.is_some();
    }
    let webapp_state = super::webapp::WebappState::from_gateway(state.clone());
    let ingress = state.ingress.clone();
    let body_max_bytes = ingress.limits().body_max_bytes;
    let rate_limit_enabled = ingress.limits().rate_limit_per_minute_per_ip > 0;
    let activity = activity_route(&webapp_state);
    #[cfg(feature = "admin")]
    let activity = if let Some(admin) = &admin_state {
        activity.layer(Extension(admin.pending_imports.clone()))
    } else {
        activity
    };
    let mut router = build_base_router(state, activity);
    router = router.layer(RequestBodyLimitLayer::new(body_max_bytes));
    router = router.layer(middleware::from_fn_with_state(
        ingress.clone(),
        caller_attribution_middleware,
    ));
    if rate_limit_enabled {
        router = router.layer(middleware::from_fn_with_state(
            ingress.clone(),
            rate_limit_middleware,
        ));
    }

    // ── #772 admin UI (opt-in feature + runtime flag) ─────────────────────
    #[cfg(feature = "admin")]
    let router = if let Some(admin_st) = admin_state {
        let debug_router = super::admin::build_v1_debug_router(admin_st.clone());
        let admin_router = super::admin::build_admin_router(admin_st.clone());
        let redirect_target = admin_path.trim_end_matches('/').to_string();
        // nest adds the prefix; requests to e.g. `/admin/api/health` are
        // forwarded to the sub-router as `/api/health`.
        // Also redirect `GET /?...` to `/admin?...` so callers opening
        // `http://127.0.0.1:<port>/?tab=connectors&dcc=...` land directly in the UI.
        tracing::info!("Admin UI mounted at {admin_path}");
        router
            .route(
                "/",
                routing::get(move |uri: axum::http::Uri| {
                    let target = redirect_target.clone();
                    async move {
                        let dest = match uri.query() {
                            Some(q) if !q.is_empty() => format!("{target}?{q}"),
                            _ => target,
                        };
                        axum::response::Redirect::temporary(&dest)
                    }
                }),
            )
            .nest(admin_path, admin_router)
            .merge(debug_router)
            .merge(marketplace_ws_router(admin_st))
    } else {
        router
    };

    let core_router = router
        .layer(middleware::from_fn(origin_guard))
        .layer(cors_layer());

    let mut webapp_router = super::webapp::build_webapp_subrouter(webapp_state, body_max_bytes);
    if rate_limit_enabled {
        webapp_router = webapp_router.layer(middleware::from_fn_with_state(
            ingress,
            rate_limit_middleware,
        ));
    }

    core_router
        .nest("/webapp/v1", webapp_router)
        .layer(TraceLayer::new_for_http())
}

/// The router for the remote (LAN) listener: everything but `/webapp/v1`.
///
/// The website Send To surface is for the Meshy website in the browser on this
/// computer. It answers only on the loopback listener, so a LAN listener never
/// lets another device download into or launch apps on this one.
pub fn without_webapp_routes(router: Router) -> Router {
    router.layer(middleware::from_fn(hide_webapp_routes))
}

async fn hide_webapp_routes(
    req: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    let is_webapp = |path: &str| path == "/webapp/v1" || path.starts_with("/webapp/v1/");
    let matched = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .is_some_and(|matched| is_webapp(matched.as_str()));
    if matched || is_webapp(req.uri().path()) {
        return axum::response::IntoResponse::into_response(axum::http::StatusCode::NOT_FOUND);
    }
    next.run(req).await
}

fn activity_route(webapp: &super::webapp::WebappState) -> routing::MethodRouter<GatewayState> {
    let activity = routing::get(super::lifecycle::activity_endpoint);
    if webapp.import_enabled {
        activity.layer(Extension(webapp.jobs.clone()))
    } else {
        activity
    }
}

fn build_base_router(state: GatewayState, activity: routing::MethodRouter<GatewayState>) -> Router {
    Router::new()
        .route("/v1/activity", activity)
        .route("/health", routing::get(handle_health))
        .route("/instances", routing::get(handle_instances))
        // GET /mcp → SSE stream; POST /mcp → JSON-RPC handler
        .route(
            "/mcp",
            routing::get(handle_gateway_get).post(handle_gateway_mcp),
        )
        .route("/mcp/{instance_id}", routing::post(handle_proxy_instance))
        .route("/mcp/dcc/{dcc_type}", routing::post(handle_proxy_dcc))
        .route("/gateway/yield", routing::post(handle_gateway_yield))
        // ── #654 dynamic-capability REST API ─────────────────────────
        .route("/v1/instances", routing::get(handle_instances))
        .route(
            "/v1/instances/{instance_id}/context",
            routing::get(handle_v1_instance_context),
        )
        .route(
            "/v1/instances/register",
            routing::post(handle_v1_instances_register),
        )
        .route(
            "/v1/instances/heartbeat",
            routing::post(handle_v1_instances_heartbeat),
        )
        .route(
            "/v1/instances/deregister",
            routing::post(handle_v1_instances_deregister),
        )
        .route("/v1/healthz", routing::get(handle_v1_healthz))
        .route("/v1/readyz", routing::get(handle_v1_readyz))
        .route("/v1/feedback", routing::post(handle_v1_feedback))
        .route("/v1/openapi.json", routing::get(handle_v1_openapi))
        .route("/docs", routing::get(handle_v1_docs))
        .route("/v1/skills", routing::get(handle_v1_skills))
        .route("/v1/list_skills", routing::post(handle_v1_list_skills))
        .route("/v1/search", routing::post(handle_v1_search))
        .route("/v1/load_skill", routing::post(handle_v1_load_skill))
        .route("/v1/unload_skill", routing::post(handle_v1_unload_skill))
        .route("/v1/describe", routing::post(handle_v1_describe))
        .route("/v1/tools/{slug}", routing::get(handle_v1_describe_path))
        .route(
            "/v1/dcc/{dcc_type}/instances/{instance_id}/call",
            routing::post(handle_v1_dcc_instance_call),
        )
        .route(
            "/v1/dcc/{dcc_type}/instances/{instance_id}/describe",
            routing::get(handle_v1_dcc_instance_describe),
        )
        .route(
            "/v1/dcc/{dcc_type}/instances/{instance_id}/stop",
            routing::post(handle_v1_dcc_instance_stop),
        )
        .route("/v1/call", routing::post(handle_v1_call))
        .route("/v1/call_batch", routing::post(handle_v1_call_batch))
        .route("/v1/context", routing::get(handle_v1_context))
        // ── #1505 gateway-controlled binary updates ──────────────────────
        .route("/v1/update/check", routing::get(handle_v1_update_check))
        .route(
            "/v1/update/download/{binary_name}",
            routing::get(handle_v1_update_download),
        )
        .with_state(state)
}

/// Build a standalone router for the `/marketplace/ws` WebSocket endpoint.
///
/// This router has its own state type (`MarketplaceWsState`) and is merged
/// into the main gateway router when the admin feature is enabled.
#[cfg(feature = "admin")]
fn marketplace_ws_router(admin_state: super::admin::state::AdminState) -> Router {
    let ws_state = MarketplaceWsState::new(admin_state);
    // Installs packages on this computer: loopback peers only, like the admin
    // marketplace endpoints.
    Router::new()
        .route("/marketplace/ws", routing::get(handle_marketplace_ws))
        .route_layer(axum::middleware::from_fn(
            super::admin::application::product::local_only,
        ))
        .with_state(ws_state)
}
