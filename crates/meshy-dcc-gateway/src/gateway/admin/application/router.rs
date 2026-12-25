//! Admin UI axum router — registered only when the `admin` feature is enabled.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::handler::Handler;
use axum::http::Method;
use axum::middleware::{self, Next, from_fn};
use axum::response::Response;
use axum::{Router, routing};
#[cfg(feature = "import")]
use tower_http::limit::RequestBodyLimitLayer;

use crate::gateway::http_limits::GatewayIngressState;
use crate::gateway::origin_guard::own_page_only;

use super::super::infra::integrations::{
    handle_admin_integration_test, handle_admin_integration_update, handle_admin_integrations,
};
use super::super::state::AdminState;
use super::agent_trace::handle_v1_debug_agent_trace_packet;
use super::analytics::{
    handle_admin_analytics_export, handle_admin_analytics_heatmap, handle_admin_analytics_overview,
    handle_admin_analytics_timeseries,
};
use super::artifacts::handle_admin_artifacts;
#[cfg(feature = "import")]
use super::cloud::{
    handle_cloud_auth_login, handle_cloud_auth_logout, handle_cloud_auth_status,
    handle_cloud_library, handle_cloud_resolve_download, handle_pending_imports_confirm,
    handle_pending_imports_dismiss, handle_pending_imports_enqueue, handle_pending_imports_list,
};
use super::events::handle_admin_events;
use super::experiments::{
    handle_experiment_create, handle_experiment_detail, handle_experiment_judge_result,
    handle_experiment_run, handle_experiments_list,
};
use super::feedback::handle_admin_feedback;
use super::general::{
    handle_admin_activity, handle_admin_governance, handle_admin_traffic,
    handle_admin_traffic_export, handle_admin_ui,
};
use super::handlers::{
    handle_admin_calls, handle_admin_debug_bundle, handle_admin_deregistered,
    handle_admin_instance_update, handle_admin_instances, handle_admin_issue_report,
    handle_admin_logs, handle_admin_search_telemetry, handle_admin_skill_detail,
    handle_admin_skills, handle_admin_stats, handle_admin_tasks, handle_admin_tools,
    handle_admin_trace_detail, handle_admin_traces, handle_admin_workers, handle_admin_workflows,
    handle_v1_debug_trace_lookup,
};
use super::health::{handle_admin_health, handle_admin_reliability};
use super::marketplace::{
    handle_marketplace_add_source, handle_marketplace_catalog, handle_marketplace_install,
    handle_marketplace_installed, handle_marketplace_outdated, handle_marketplace_sources,
    handle_marketplace_uninstall, handle_marketplace_update,
};
use super::memory::{handle_admin_memory, handle_admin_memory_forget};
use super::product::{
    handle_agent_skill, handle_agents, handle_connector_activity, handle_connector_install,
    handle_connector_projects, handle_connectors, handle_pick_path, handle_report, handle_settings,
    handle_settings_update, handle_telemetry_preview, handle_update, local_only,
};
use super::recordings::{
    handle_recording_compile, handle_recording_replay_validate, handle_recording_review,
    handle_recording_review_body, handle_recording_start, handle_recording_stop,
};
use super::sessions::{handle_admin_session_detail, handle_admin_sessions};
use super::skill_library::{handle_skill_library, handle_skill_library_reload};
use super::skill_paths::{
    handle_admin_skill_path_add, handle_admin_skill_path_delete, handle_admin_skill_paths,
};

async fn track_admin_write(
    State(ingress): State<Arc<GatewayIngressState>>,
    request: Request,
    next: Next,
) -> Response {
    let _write = matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
    .then(|| ingress.begin_admin_write());
    next.run(request).await
}

/// Where the management page's import routes are served.
#[cfg(feature = "import")]
const ADMIN_IMPORTS_SURFACE: &str = "/admin/api/imports";

/// Build the admin sub-router.
///
/// Mount this under `admin_path` (default `"/admin"`) on the main gateway
/// router when `admin_enabled = true`.
///
/// Routes provided:
/// - `GET  /`              → HTML dashboard
/// - `GET  /api/instances` → JSON instance list
/// - `GET  /api/tools`     → JSON tool list
/// - `GET  /api/skills`    → JSON skill list
/// - `GET  /api/skill-detail?name=...` → one skill's detailed markdown/info
/// - `GET  /api/calls`              → JSON recent calls
/// - `GET  /api/traces`             → JSON recent dispatch traces (Phase 2)
/// - `GET  /api/traces/{request_id}` → full trace waterfall for one call
/// - `GET  /api/traffic`            → capture state + retained safe traffic metadata
/// - `GET  /api/traffic/export`     → retained safe traffic metadata as JSONL
/// - `GET  /api/issue-report/{request_id}` → downloadable JSON issue report
/// - `GET  /api/workflows`          → agent/session workflow projection
/// - `GET  /api/stats?range=1h|24h|7d` → aggregated call statistics (Phase 3)
/// - `GET  /api/governance`        → traffic policy/capture/redaction/pressure state
/// - `GET  /api/workers`            → per-instance worker cards (Phase 4)
/// - `GET  /api/deregistered`       → recently auto-deregistered rows
/// - `GET  /api/sessions`           → DCC/agent session inventory + KPI summary
/// - `GET  /api/logs`               → JSON event log
/// - `GET  /api/health`             → JSON health summary
/// - `GET  /api/feedback`           → persisted per-instance feedback aggregation
/// - `GET  /api/connectors`, `POST /api/connectors/install`,
///   `GET  /api/agents`, `POST /api/agents/skill`, `POST /api/report`,
///   `GET|PUT /api/settings`, `GET /api/telemetry/preview` → see `product`
/// - `GET /api/imports/targets`, `POST /api/imports/import`,
///   `GET /api/imports/jobs/{job_id}`, `POST /api/imports/jobs/{job_id}/resolve`
///   → the gateway's import service (`gateway::import`), for this page only
pub fn build_admin_router(state: AdminState) -> Router {
    // Changes to this computer (installs, code the apps will run, config
    // files, account, and imports): loopback peers and the gateway's own page
    // only. A remote viewer runs the CLI there instead.
    let local_changes = Router::new()
        .route("/api/pick-path", routing::post(handle_pick_path))
        .route(
            "/api/connectors/{dcc_type}/projects",
            routing::get(handle_connector_projects),
        )
        .route(
            "/api/connectors/activity",
            routing::post(handle_connector_activity),
        )
        .route(
            "/api/connectors/install",
            routing::post(handle_connector_install),
        )
        .route("/api/agents/skill", routing::post(handle_agent_skill))
        .route("/api/report", routing::post(handle_report))
        .route("/api/update", routing::post(handle_update))
        .route("/api/settings", routing::put(handle_settings_update))
        .route(
            "/api/telemetry/preview",
            routing::get(handle_telemetry_preview),
        )
        .route(
            "/api/skill-library/reload",
            routing::post(handle_skill_library_reload),
        )
        .route(
            "/api/skill-paths",
            routing::post(handle_admin_skill_path_add),
        )
        .route(
            "/api/skill-paths/{id}",
            routing::delete(handle_admin_skill_path_delete),
        )
        .route(
            "/api/integrations",
            routing::put(handle_admin_integration_update),
        )
        .route(
            "/api/integrations/test",
            routing::post(handle_admin_integration_test),
        )
        .route(
            "/api/marketplace/install",
            routing::post(handle_marketplace_install),
        )
        .route(
            "/api/marketplace/uninstall",
            routing::post(handle_marketplace_uninstall),
        )
        .route(
            "/api/marketplace/sources",
            routing::post(handle_marketplace_add_source),
        )
        .route(
            "/api/marketplace/update",
            routing::post(handle_marketplace_update),
        );
    #[cfg(feature = "import")]
    let local_changes = local_changes
        .route(
            "/api/cloud/auth/status",
            routing::get(handle_cloud_auth_status),
        )
        .route(
            "/api/cloud/auth/login",
            routing::post(handle_cloud_auth_login),
        )
        .route(
            "/api/cloud/auth/logout",
            routing::post(handle_cloud_auth_logout),
        )
        .route("/api/cloud/library", routing::get(handle_cloud_library))
        .route(
            "/api/cloud/library/resolve-download",
            routing::post(handle_cloud_resolve_download),
        )
        .route(
            "/api/pending-imports",
            routing::get(handle_pending_imports_list).post(handle_pending_imports_enqueue),
        )
        .route(
            "/api/pending-imports/{id}/confirm",
            routing::post(handle_pending_imports_confirm),
        )
        .route(
            "/api/pending-imports/{id}/dismiss",
            routing::post(handle_pending_imports_dismiss),
        )
        .nest(
            "/api/imports",
            crate::gateway::import::import_routes(
                state.imports().clone(),
                ADMIN_IMPORTS_SURFACE,
                None,
            )
            .merge(crate::gateway::import::import_cancel_routes(
                state.imports().clone(),
                ADMIN_IMPORTS_SURFACE,
            ))
            .layer(RequestBodyLimitLayer::new(
                crate::gateway::import::import_body_limit(
                    state.gateway.ingress.limits().body_max_bytes,
                ),
            )),
        );
    let local_changes = local_changes
        .route_layer(from_fn(own_page_only))
        .route_layer(axum::middleware::from_fn(local_only));
    Router::new()
        .merge(local_changes)
        .route("/api/connectors", routing::get(handle_connectors))
        .route("/api/agents", routing::get(handle_agents))
        .route("/api/settings", routing::get(handle_settings))
        .route("/api/skill-library", routing::get(handle_skill_library))
        .route("/", routing::get(handle_admin_ui))
        .route("/api/activity", routing::get(handle_admin_activity))
        .route("/api/instances", routing::get(handle_admin_instances))
        .route(
            "/api/instances/{instance_id}/update",
            routing::post(handle_admin_instance_update),
        )
        .route("/api/tools", routing::get(handle_admin_tools))
        .route("/api/skills", routing::get(handle_admin_skills))
        .route("/api/skill-detail", routing::get(handle_admin_skill_detail))
        .route("/api/calls", routing::get(handle_admin_calls))
        .route("/api/traces", routing::get(handle_admin_traces))
        .route("/api/traffic", routing::get(handle_admin_traffic))
        .route(
            "/api/traffic/export",
            routing::get(handle_admin_traffic_export),
        )
        .route(
            "/api/traces/{request_id}",
            routing::get(handle_admin_trace_detail),
        )
        .route("/api/tasks", routing::get(handle_admin_tasks))
        .route("/api/workflows", routing::get(handle_admin_workflows))
        .route(
            "/api/debug-bundle/{request_id}",
            routing::get(handle_admin_debug_bundle),
        )
        .route(
            "/api/issue-report/{request_id}",
            routing::get(handle_admin_issue_report),
        )
        .route("/api/skill-paths", routing::get(handle_admin_skill_paths))
        .route("/api/logs", routing::get(handle_admin_logs))
        .route("/api/feedback", routing::get(handle_admin_feedback))
        .route("/api/memory", routing::get(handle_admin_memory))
        .route(
            "/api/memory/forget",
            routing::post(handle_admin_memory_forget.layer(from_fn(own_page_only))),
        )
        .route("/api/deregistered", routing::get(handle_admin_deregistered))
        .route("/api/sessions", routing::get(handle_admin_sessions))
        .route("/api/stats", routing::get(handle_admin_stats))
        .route(
            "/api/analytics/overview",
            routing::get(handle_admin_analytics_overview),
        )
        .route(
            "/api/analytics/timeseries",
            routing::get(handle_admin_analytics_timeseries),
        )
        .route(
            "/api/analytics/heatmap",
            routing::get(handle_admin_analytics_heatmap),
        )
        .route(
            "/api/analytics/export",
            routing::get(handle_admin_analytics_export),
        )
        .route("/api/governance", routing::get(handle_admin_governance))
        .route(
            "/api/search-telemetry",
            routing::get(handle_admin_search_telemetry),
        )
        .route("/api/workers", routing::get(handle_admin_workers))
        .route("/api/health", routing::get(handle_admin_health))
        .route("/api/reliability", routing::get(handle_admin_reliability))
        .route(
            "/api/sessions/{session_id}",
            routing::get(handle_admin_session_detail),
        )
        .route("/api/events", routing::get(handle_admin_events))
        .route("/api/experiments", routing::get(handle_experiments_list))
        .route(
            "/api/experiments/{experiment_id}",
            routing::get(handle_experiment_detail),
        )
        .route("/api/artifacts", routing::get(handle_admin_artifacts))
        .route("/api/integrations", routing::get(handle_admin_integrations))
        .route(
            "/api/marketplace/catalog",
            routing::get(handle_marketplace_catalog),
        )
        .route(
            "/api/marketplace/installed",
            routing::get(handle_marketplace_installed),
        )
        .route(
            "/api/marketplace/sources",
            routing::get(handle_marketplace_sources),
        )
        .route(
            "/api/marketplace/outdated",
            routing::get(handle_marketplace_outdated),
        )
        .route_layer(middleware::from_fn_with_state(
            state.gateway.ingress.clone(),
            track_admin_write,
        ))
        .with_state(state)
}

/// Build stable `/v1/debug/*` routes backed by the admin trace store.
pub fn build_v1_debug_router(state: AdminState) -> Router {
    let own_page_v1_routes = Router::new()
        .route(
            "/v1/recordings/start",
            routing::post(handle_recording_start),
        )
        .route("/v1/recordings/stop", routing::post(handle_recording_stop))
        .route(
            "/v1/recordings/review",
            routing::post(handle_recording_review_body),
        )
        .route(
            "/v1/recordings/compile",
            routing::post(handle_recording_compile),
        )
        .route(
            "/v1/recordings/replay/validate",
            routing::post(handle_recording_replay_validate),
        )
        .route(
            "/v1/recordings/{recording_id}",
            routing::get(handle_recording_review),
        )
        .route(
            "/v1/experiments/{experiment_id}/runs",
            routing::post(handle_experiment_run),
        )
        .route(
            "/v1/experiments/{experiment_id}/judge-results",
            routing::post(handle_experiment_judge_result),
        )
        .route_layer(from_fn(own_page_only));
    Router::new()
        .merge(own_page_v1_routes)
        .route(
            "/v1/experiments",
            routing::get(handle_experiments_list)
                .post(handle_experiment_create.layer(from_fn(own_page_only))),
        )
        .route(
            "/v1/experiments/{experiment_id}",
            routing::get(handle_experiment_detail),
        )
        .route("/v1/debug/instances", routing::get(handle_admin_instances))
        .route("/v1/debug/activity", routing::get(handle_admin_activity))
        .route("/v1/debug/calls", routing::get(handle_admin_calls))
        .route("/v1/debug/traces", routing::get(handle_admin_traces))
        .route("/v1/debug/traffic", routing::get(handle_admin_traffic))
        .route(
            "/v1/debug/traffic/export",
            routing::get(handle_admin_traffic_export),
        )
        .route(
            "/v1/debug/traces/{request_id}",
            routing::get(handle_admin_trace_detail),
        )
        .route(
            "/v1/debug/trace-context/{lookup_id}",
            routing::get(handle_v1_debug_trace_lookup),
        )
        .route(
            "/v1/debug/agent-traces/{lookup_id}",
            routing::get(handle_v1_debug_agent_trace_packet),
        )
        .route("/v1/debug/tasks", routing::get(handle_admin_tasks))
        .route("/v1/debug/workflows", routing::get(handle_admin_workflows))
        .route(
            "/v1/debug/issue-reports/{request_id}",
            routing::get(handle_admin_issue_report),
        )
        .route(
            "/v1/debug/bundles/{request_id}",
            routing::get(handle_admin_debug_bundle),
        )
        .route("/v1/debug/logs", routing::get(handle_admin_logs))
        .route(
            "/v1/debug/deregistered",
            routing::get(handle_admin_deregistered),
        )
        .route("/v1/debug/stats", routing::get(handle_admin_stats))
        .route(
            "/v1/debug/analytics/overview",
            routing::get(handle_admin_analytics_overview),
        )
        .route(
            "/v1/debug/analytics/timeseries",
            routing::get(handle_admin_analytics_timeseries),
        )
        .route(
            "/v1/debug/analytics/heatmap",
            routing::get(handle_admin_analytics_heatmap),
        )
        .route(
            "/v1/debug/analytics/export",
            routing::get(handle_admin_analytics_export),
        )
        .route(
            "/v1/debug/governance",
            routing::get(handle_admin_governance),
        )
        .route(
            "/v1/debug/search-telemetry",
            routing::get(handle_admin_search_telemetry),
        )
        .route(
            "/v1/debug/integrations",
            routing::get(handle_admin_integrations),
        )
        .route("/v1/debug/health", routing::get(handle_admin_health))
        .route("/v1/debug/sessions", routing::get(handle_admin_sessions))
        .route(
            "/v1/debug/sessions/{session_id}",
            routing::get(handle_admin_session_detail),
        )
        .route("/v1/debug/events", routing::get(handle_admin_events))
        .route("/v1/debug/artifacts", routing::get(handle_admin_artifacts))
        .route_layer(middleware::from_fn_with_state(
            state.gateway.ingress.clone(),
            track_admin_write,
        ))
        .with_state(state)
}
