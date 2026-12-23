//! Endpoints behind the user-facing pages of `meshy-dcc ui`: connectors, the
//! agent Skill, bug reports, updates, and settings.
//!
//! All product operations execute in-process via `meshy-dcc-ops`, sharing one
//! implementation and JSON contract with the `meshy-dcc` CLI. Endpoints that
//! modify this computer answer only loopback peers; a remote viewer gets
//! `local_only` and runs the CLI there.
//!
//! - `GET  /api/connectors`         — connector catalog + install receipts
//! - `GET  /api/connectors/{dcc_type}/projects` — local project suggestions
//! - `POST /api/connectors/install` — execute connector install + record receipt
//! - `GET  /api/agents`             — agent Skill status for all known agents
//! - `POST /api/agents/skill`       — install/update/remove agent Skill
//! - `POST /api/report`             — preview or send a public-safe bug report
//! - `POST /api/update`             — stage updates in-process, then spawn a
//!   detached `meshy-dcc gateway restart` so this HTTP 202 reply returns first

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use meshy_dcc_gateway_ensure::registered_service::replacement_idle_timeout;
use meshy_dcc_lifecycle::application::install::InstallExecutionReport;
use meshy_dcc_lifecycle::domain::install::InstallRequest;
use meshy_dcc_ops::agent_skill;
use meshy_dcc_ops::connectors;
use meshy_dcc_ops::connectors::usage::{self, Attempt};
use meshy_dcc_ops::path_picker::{Outcome, pick};
use meshy_dcc_ops::report::{self, InProcessGatewayReportContext};
use meshy_dcc_ops::update::{
    CLI_BINARY_NAME, SERVER_BINARY_NAME, StageTarget, apply_checked_update,
    package_managed_payload, resolve_installed_binary_version, stage_gateway_update_from_check,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::gateway::admin::state::AdminState;

/// Overrides the `meshy-dcc` executable path for detached gateway restart and
/// explicit CLI update staging (tests, unusual layouts).
pub const CLI_BIN_ENV: &str = "MESHY_DCC_CLI_BIN";

/// Overrides the sibling `meshy-dcc-server` executable path for explicit
/// server update staging (tests, unusual layouts).
pub const SERVER_BIN_ENV: &str = "MESHY_DCC_SERVER_BIN";

const READ_TIMEOUT: Duration = Duration::from_secs(60);
// ponytail: one fixed ceiling; downloads of a large adapter on a slow link may need more.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);
// Above the 600 s ceiling for downloading and staging updates.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(900);

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({"ok": false, "error": code, "message": message.into()})),
    )
        .into_response()
}

/// Route layer: only a peer on this computer may change it.
pub async fn local_only(req: Request<Body>, next: Next) -> Response {
    let local = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(addr)| addr.ip().is_loopback());
    if !local {
        return error(
            StatusCode::FORBIDDEN,
            "local_only",
            "this change can only be made on the computer the gateway runs on",
        );
    }
    next.run(req).await
}

/// The CLI next to this executable, or this executable when it is the CLI.
fn cli_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(CLI_BIN_ENV).filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let exe = meshy_dcc_ops::current_exe::current_exe().ok()?;
    if exe.file_stem().is_some_and(|stem| stem == "meshy-dcc") {
        return Some(exe);
    }
    let sibling = exe.with_file_name(format!("meshy-dcc{}", std::env::consts::EXE_SUFFIX));
    sibling.is_file().then_some(sibling)
}

/// The standalone server executable when running as `meshy-dcc-server`, when
/// `meshy-dcc-server` sits beside the running executable or beside `cli_exe`,
/// or when overridden via [`SERVER_BIN_ENV`].
fn server_path(cli_exe: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(SERVER_BIN_ENV).filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(path));
    }
    if let Ok(exe) = meshy_dcc_ops::current_exe::current_exe() {
        if exe
            .file_stem()
            .is_some_and(|stem| stem == SERVER_BINARY_NAME)
        {
            return Some(exe);
        }
        let sibling = exe.with_file_name(format!(
            "{SERVER_BINARY_NAME}{}",
            std::env::consts::EXE_SUFFIX
        ));
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    let cli = cli_exe?;
    let resolved_cli = meshy_dcc_ops::current_exe::resolve(cli);
    let sibling = resolved_cli.with_file_name(format!(
        "{SERVER_BINARY_NAME}{}",
        std::env::consts::EXE_SUFFIX
    ));
    sibling.is_file().then_some(sibling)
}

/// A catalog or agent id.
fn valid_id(value: &str) -> bool {
    value
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// One install at a time: two would race on the same host files.
fn install_lock() -> &'static Arc<tokio::sync::Mutex<()>> {
    static LOCK: OnceLock<Arc<tokio::sync::Mutex<()>>> = OnceLock::new();
    LOCK.get_or_init(|| Arc::new(tokio::sync::Mutex::new(())))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PickPathBody {
    dcc_type: String,
    mode: meshy_dcc_ops::path_picker::Mode,
    initial_dir: Option<PathBuf>,
}

// Dropping the selection cancels the native dialog. Give a simultaneous
// shutdown or deadline priority over a late selection, including during drain.
async fn wait_for_picker(
    mut stopping: tokio::sync::watch::Receiver<bool>,
    limit: Duration,
    selection: impl Future<Output = Outcome>,
) -> Outcome {
    tokio::select! {
        biased;
        _ = stopping.wait_for(|stop| *stop) => Outcome::Unavailable,
        _ = tokio::time::sleep(limit) => Outcome::Unavailable,
        outcome = selection => outcome,
    }
}

pub async fn handle_pick_path(
    State(state): State<AdminState>,
    headers: axum::http::HeaderMap,
    body: Result<Json<PickPathBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    use axum::http::header::{CACHE_CONTROL, ORIGIN};

    // own_page_only also allows non-browser clients. This is a browser UI action.
    if !headers.contains_key(ORIGIN) {
        return crate::gateway::origin_guard::own_page_forbidden();
    }
    let Ok(Json(body)) = body else {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            "Invalid selection request",
        );
    };
    // Keep the dialog attached to the request. Do not detach it like an install.
    let selection = pick(body.dcc_type, body.mode, body.initial_dir);
    let stopping = state.gateway.yield_tx.subscribe();
    let response = match wait_for_picker(stopping, Duration::from_secs(300), selection).await {
        Outcome::Picked(path) => json!({"ok":true,"cancelled":false,"path":path}),
        Outcome::Cancelled => json!({"ok":true,"cancelled":true}),
        Outcome::Busy => {
            return error(
                StatusCode::CONFLICT,
                "picker_in_progress",
                "Dialog already open",
            );
        }
        Outcome::InvalidConnector => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_dcc_type",
                "Unknown connector",
            );
        }
        Outcome::Unavailable => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "picker_unavailable",
                "Dialog unavailable",
            );
        }
    };
    ([(CACHE_CONTROL, "no-store")], Json(response)).into_response()
}

/// Folder names are private to this page. A stalled filesystem lookup may
/// outlive the request, so keep the permit until the worker actually exits.
pub async fn handle_connector_projects(
    axum::extract::Path(dcc_type): axum::extract::Path<String>,
) -> Response {
    static LOOKUPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let Ok(permit) = LOOKUPS.try_acquire() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "projects_busy",
            "Project lookup busy",
        );
    };
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let projects = connectors::projects::discover(&dcc_type, || {
            let mut builder = tempfile::Builder::new();
            builder.prefix("meshy-hub-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(std::fs::Permissions::from_mode(0o700));
            }
            builder.tempdir()
        });
        Json(json!({"dcc_type": dcc_type, "projects": projects}))
    });
    match tokio::time::timeout(Duration::from_secs(5), task).await {
        Ok(Ok(body)) => ([(axum::http::header::CACHE_CONTROL, "no-store")], body).into_response(),
        _ => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "projects_unavailable",
            "Project lookup unavailable",
        ),
    }
}

/// `GET /admin/api/connectors`
pub async fn handle_connectors() -> Response {
    let offline = match connectors::install_offline_from_env() {
        Ok(offline) => offline,
        Err(message) => return error(StatusCode::BAD_GATEWAY, "connectors_failed", message),
    };
    let catalog = connectors::catalog_path_from_env();
    match tokio::time::timeout(
        READ_TIMEOUT,
        connectors::list_connectors(catalog.as_deref(), offline),
    )
    .await
    {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(err)) => error(
            StatusCode::BAD_GATEWAY,
            "connectors_failed",
            format!("{err:#}"),
        ),
        Err(_) => error(
            StatusCode::GATEWAY_TIMEOUT,
            "operation_timeout",
            format!(
                "listing connectors did not finish within {} s",
                READ_TIMEOUT.as_secs()
            ),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct InstallConnectorBody {
    pub dcc_type: String,
    /// Absolute project root, for connectors installed per project.
    #[serde(default)]
    pub project: Option<PathBuf>,
    /// Absolute path of the app, when the installer could not find it on its own.
    #[serde(default)]
    pub dcc_path: Option<PathBuf>,
}

/// Run an install worker while keeping both `lock` and the gateway's busy
/// admin-write counter held for the full lifetime of the worker — even when
/// the HTTP deadline fires first and the worker keeps running in the
/// background.
pub(crate) async fn run_connector_install_with_timeout<F>(
    s: &AdminState,
    lock: &'static Arc<tokio::sync::Mutex<()>>,
    timeout: Duration,
    usage: Attempt,
    work: F,
) -> Response
where
    F: Future<Output = anyhow::Result<InstallExecutionReport>> + Send + 'static,
{
    let Ok(lock_guard) = Arc::clone(lock).try_lock_owned() else {
        usage.failed("install_in_progress");
        return error(
            StatusCode::CONFLICT,
            "install_in_progress",
            "another connector is being installed",
        );
    };
    let busy_guard = s.gateway.ingress.begin_owned_admin_write();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let result = work.await;
        drop(lock_guard);
        drop(busy_guard);
        let _ = tx.send(result);
    });

    // The worker can outlive the page. Record its result even on disconnect,
    // and only the timeout if the HTTP deadline wins.
    let result = tokio::spawn(async move {
        let result = tokio::time::timeout(timeout, rx).await;
        match &result {
            Ok(Ok(Ok(report))) => usage.report(report),
            Err(_) => usage.failed("operation_timeout"),
            _ => usage.failed("install_failed"),
        }
        result
    })
    .await;
    let Ok(result) = result else {
        return error(
            StatusCode::BAD_GATEWAY,
            "install_failed",
            "connector install task exited unexpectedly",
        );
    };
    match result {
        Ok(Ok(Ok(report))) => Json(report).into_response(),
        Ok(Ok(Err(err))) => error(
            StatusCode::BAD_GATEWAY,
            "install_failed",
            format!("{err:#}"),
        ),
        Ok(Err(_)) => error(
            StatusCode::BAD_GATEWAY,
            "install_failed",
            "connector install task exited unexpectedly",
        ),
        Err(_) => error(
            StatusCode::GATEWAY_TIMEOUT,
            "operation_timeout",
            format!(
                "connector install did not finish within {} s; it may still be completing in the background",
                timeout.as_secs()
            ),
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorActivity {
    dcc_type: String,
    outcome: usage::FormAction,
}

pub async fn handle_connector_activity(Json(body): Json<ConnectorActivity>) -> Response {
    if crate::gateway::telemetry::host_type(&body.dcc_type) == "other" {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_dcc_type",
            "unknown connector",
        );
    }
    usage::form(&body.dcc_type, body.outcome);
    Json(json!({"ok":true})).into_response()
}

/// `POST /admin/api/connectors/install`
pub async fn handle_connector_install(
    State(s): State<AdminState>,
    Json(body): Json<InstallConnectorBody>,
) -> Response {
    let usage = Attempt::submitted(&body.dcc_type, false);
    if !valid_id(&body.dcc_type) {
        usage.failed("invalid_dcc_type");
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_dcc_type",
            "unknown connector",
        );
    }
    if let Some(project) = &body.project
        && !Path::new(project).is_absolute()
    {
        usage.failed("invalid_project");
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_project",
            "the project folder must be a full path",
        );
    }
    if let Some(dcc_path) = &body.dcc_path
        && !dcc_path.is_absolute()
    {
        usage.failed("invalid_dcc_path");
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_dcc_path",
            "the app location must be a full path",
        );
    }
    let offline = match connectors::install_offline_from_env() {
        Ok(offline) => offline,
        Err(message) => {
            usage.failed("install_failed");
            return error(StatusCode::BAD_GATEWAY, "install_failed", message);
        }
    };
    let request = InstallRequest {
        dcc_type: body.dcc_type,
        version: None,
        catalog_path: connectors::catalog_path_from_env(),
        python: connectors::install_python_from_env(),
        dcc_path: body.dcc_path.or_else(connectors::dcc_path_from_env),
        plugin_source: connectors::plugin_source_from_env(),
        adobe_debug_root: connectors::adobe_debug_root_from_env(),
        project: body.project,
    };
    run_connector_install_with_timeout(
        &s,
        install_lock(),
        INSTALL_TIMEOUT,
        usage,
        connectors::execute_connector_install(request, offline, true),
    )
    .await
}

/// `GET /admin/api/agents`
pub async fn handle_agents() -> Response {
    let task = tokio::task::spawn_blocking(|| {
        let targets = agent_skill::named_targets(&["*".to_string()])?;
        agent_skill::run(&targets, false, false)
    });
    match tokio::time::timeout(READ_TIMEOUT, task).await {
        Ok(Ok(Ok(value))) => Json(value).into_response(),
        Ok(Ok(Err(err))) => error(StatusCode::BAD_GATEWAY, "agents_failed", format!("{err:#}")),
        Ok(Err(err)) => error(StatusCode::BAD_GATEWAY, "agents_failed", format!("{err}")),
        Err(_) => error(
            StatusCode::GATEWAY_TIMEOUT,
            "operation_timeout",
            format!(
                "listing agents did not finish within {} s",
                READ_TIMEOUT.as_secs()
            ),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct AgentSkillBody {
    pub agents: Vec<String>,
    #[serde(default)]
    pub remove: bool,
}

/// `POST /admin/api/agents/skill`
pub async fn handle_agent_skill(Json(body): Json<AgentSkillBody>) -> Response {
    if body.agents.is_empty()
        || !body
            .agents
            .iter()
            .all(|id| valid_id(id) && agent_skill::is_known_agent(id))
    {
        return error(StatusCode::BAD_REQUEST, "invalid_agent", "unknown agent");
    }
    let agents = body.agents;
    let remove = body.remove;
    let task = tokio::task::spawn_blocking(move || {
        let targets = agent_skill::named_targets(&agents)?;
        let value = agent_skill::run(&targets, remove, true)?;
        if !remove && value["failed"] != true {
            for agent in targets.iter().flat_map(|t| &t.agents) {
                if agent != "custom" {
                    crate::gateway::telemetry::bump(&format!("agent:{agent}"));
                }
            }
        }
        Ok::<Value, anyhow::Error>(value)
    });
    match tokio::time::timeout(READ_TIMEOUT, task).await {
        Ok(Ok(Ok(value))) => Json(value).into_response(),
        Ok(Ok(Err(err))) => error(
            StatusCode::BAD_GATEWAY,
            "agent_skill_failed",
            format!("{err:#}"),
        ),
        Ok(Err(err)) => error(
            StatusCode::BAD_GATEWAY,
            "agent_skill_failed",
            format!("{err}"),
        ),
        Err(_) => error(
            StatusCode::GATEWAY_TIMEOUT,
            "operation_timeout",
            format!(
                "updating agent skill did not finish within {} s",
                READ_TIMEOUT.as_secs()
            ),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct ReportBody {
    /// The user's own words, 1 to 4000 characters.
    pub summary: String,
    /// Send the report; without it only the exact preview payload is returned.
    #[serde(default)]
    pub send: bool,
}

/// `POST /admin/api/report`: preview or send a public-safe bug report in-process.
pub async fn handle_report(State(s): State<AdminState>, Json(body): Json<ReportBody>) -> Response {
    if report::validate_summary(&body.summary).is_err() {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_summary",
            "describe the problem in 1 to 4000 characters",
        );
    }
    let summary = body.summary;
    let send = body.send;
    let outcome = tokio::time::timeout(READ_TIMEOUT, async move {
        let state_for_collect = s.clone();
        let summary_for_collect = summary.clone();
        let payload = tokio::task::spawn_blocking(move || {
            let ctx = InProcessGatewayReportContext {
                registry_dir: state_for_collect
                    .gateway
                    .registry
                    .registry_dir()
                    .to_path_buf(),
                own_port: state_for_collect.gateway.own_port,
                server_version: state_for_collect.gateway.server_version.clone(),
            };
            let environment = report::collect_in_process_environment(&ctx);
            let raw_entries =
                super::feedback::recent_entries_blocking(&state_for_collect, "24h", 100);
            let findings = report::project_findings(&raw_entries);
            report::build_payload(&summary_for_collect, "ui", environment, findings)
        })
        .await
        .map_err(anyhow::Error::from)??;

        if !send {
            return report::preview(&payload, report::send_command(&summary, "ui"));
        }
        let result = report::send(&payload, report::intake_url().as_deref()).await;
        if result["status"] == "sent" {
            let _ = tokio::task::spawn_blocking(|| {
                crate::gateway::telemetry::bump("bug_report");
            })
            .await;
        }
        Ok(result)
    })
    .await;

    match outcome {
        Ok(Ok(report)) => {
            let status = if report::did_not_send(&report) {
                StatusCode::BAD_GATEWAY
            } else {
                StatusCode::OK
            };
            (status, Json(report)).into_response()
        }
        Ok(Err(err)) => error(StatusCode::BAD_GATEWAY, "report_failed", format!("{err:#}")),
        Err(_) => error(
            StatusCode::GATEWAY_TIMEOUT,
            "operation_timeout",
            format!(
                "building or sending report did not finish within {} s",
                READ_TIMEOUT.as_secs()
            ),
        ),
    }
}

/// One update at a time: two would race on the same staged files.
fn update_lock() -> &'static Arc<tokio::sync::Mutex<()>> {
    static LOCK: OnceLock<Arc<tokio::sync::Mutex<()>>> = OnceLock::new();
    LOCK.get_or_init(|| Arc::new(tokio::sync::Mutex::new(())))
}

fn manifest_error_to_update_error(
    status: StatusCode,
    body: &Value,
) -> meshy_dcc_updater::UpdateError {
    let error = body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("update_check_failed")
        .to_string();
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Gateway update check failed.")
        .to_string();
    meshy_dcc_updater::UpdateError::Gateway {
        status: status.as_u16(),
        error,
        message,
    }
}

struct InProcessUpdateOutcome {
    value: Value,
    cli_exe: Option<PathBuf>,
    server_exe: Option<PathBuf>,
}

async fn run_in_process_update(s: &AdminState) -> Result<InProcessUpdateOutcome, String> {
    let (cli_exe, server_exe, server_asset, pm_marker) = tokio::task::spawn_blocking(|| {
        let cli_exe = cli_path();
        let mut server_exe = server_path(cli_exe.as_deref());
        let mut server_asset = SERVER_BINARY_NAME;
        if let Some(server) = server_exe.as_deref()
            && meshy_dcc_updater::is_server_alias(server)
        {
            server_asset = CLI_BINARY_NAME;
            if cli_exe
                .as_deref()
                .is_some_and(|cli| meshy_dcc_updater::shares_update_target(cli, server))
            {
                server_exe = None;
            }
        }
        let pm_marker = cli_exe
            .as_deref()
            .and_then(meshy_dcc_updater::package_manager::read_marker_for)
            .or_else(|| {
                server_exe
                    .as_deref()
                    .and_then(meshy_dcc_updater::package_manager::read_marker_for)
            })
            .or_else(meshy_dcc_updater::package_manager::detect);
        (cli_exe, server_exe, server_asset, pm_marker)
    })
    .await
    .map_err(|err| format!("resolving update targets failed: {err}"))?;

    if let Some(marker) = pm_marker {
        return Ok(InProcessUpdateOutcome {
            value: package_managed_payload(&marker),
            cli_exe,
            server_exe,
        });
    }

    let Some(manifest_url) = s.gateway.update_manifest_url.as_deref() else {
        return Ok(InProcessUpdateOutcome {
            value: json!({
                "status": "not_configured",
                "error": "update_manifest_url_not_configured",
                "message": "Update manifest URL is not configured for this gateway.",
                "update_available": false,
            }),
            cli_exe,
            server_exe,
        });
    };

    let Some(cli_exe) = cli_exe else {
        return Err("meshy-dcc was not found next to the gateway".to_string());
    };

    let manifest = match crate::gateway::update_manifest::fetch_update_manifest(manifest_url).await
    {
        Ok(manifest) => manifest,
        Err(err) => {
            return Ok(InProcessUpdateOutcome {
                value: json!({
                    "status": "manifest_error",
                    "error": "failed_to_fetch_update_manifest",
                    "message": err.to_string(),
                    "update_available": false,
                }),
                cli_exe: Some(cli_exe),
                server_exe,
            });
        }
    };

    let cli_version = resolve_installed_binary_version(&cli_exe, &s.gateway.server_version).await?;
    let cli_check = crate::gateway::handlers::update_impl::evaluate_manifest_entry(
        &manifest,
        CLI_BINARY_NAME,
        &cli_version,
    )
    .map_err(|(status, body)| manifest_error_to_update_error(status, &body));

    let mut value = apply_checked_update(
        CLI_BINARY_NAME,
        cli_check,
        true,
        StageTarget::Explicit(Some(cli_exe.as_path())),
    )
    .await
    .map_err(|err| format!("{err:#}"))?;

    let mut server_exe = server_exe;
    if value.get("error").is_none()
        && let Some(exe) = server_exe.as_deref()
    {
        let server = match resolve_installed_binary_version(exe, &s.gateway.server_version).await {
            Ok(server_version) => {
                let server_check = crate::gateway::handlers::update_impl::evaluate_manifest_entry(
                    &manifest,
                    server_asset,
                    &server_version,
                )
                .map_err(|(status, body)| manifest_error_to_update_error(status, &body));
                stage_gateway_update_from_check(server_asset, server_check, exe).await
            }
            Err(message) => json!({
                "status": "failed",
                "message": message,
            }),
        };
        if server["status"].as_str() == Some("retired") {
            // Standalone `meshy-dcc-server` was folded into Multi-Call `meshy-dcc`;
            // restart the gateway onto `meshy-dcc` instead of the retired binary.
            server_exe = None;
        }
        value["server_update"] = server;
    }

    if value.get("error").is_none()
        && !matches!(
            value["server_update"]["status"].as_str(),
            Some("failed" | "unknown")
        )
    {
        value["update_policy"]["running_server_restarted"] = json!(false);
        value["gateway_restart"] = json!({ "status": "skipped", "reason": "no_restart" });
    }

    Ok(InProcessUpdateOutcome {
        value,
        cli_exe: Some(cli_exe),
        server_exe,
    })
}

/// `POST /admin/api/update`: the "Update now" button.
///
/// Stages the CLI and server updates in-process using the gateway's update
/// manifest, then restarts this gateway from a detached `meshy-dcc gateway
/// restart`, so this reply reaches the page before the gateway stops. The
/// page then waits for `/admin/api/health` to report `target_version`.
/// - `restarting` (202): staged, restart started.
/// - `staged`: staged, but an app started this gateway, so it is not stopped.
/// - `up_to_date`: this gateway already runs the latest release.
/// - `update_failed` (502): the update result says why; nothing was restarted.
pub async fn handle_update(State(s): State<AdminState>) -> Response {
    let Ok(lock_guard) = Arc::clone(update_lock()).try_lock_owned() else {
        return error(
            StatusCode::CONFLICT,
            "update_in_progress",
            "an update is already running",
        );
    };
    let busy_guard = s.gateway.ingress.begin_owned_admin_write();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let state_for_update = s.clone();
    tokio::spawn(async move {
        let result = run_in_process_update(&state_for_update).await;
        let _ = tx.send((result, lock_guard, busy_guard));
    });
    let (outcome, _lock_guard, _busy_guard) = match tokio::time::timeout(UPDATE_TIMEOUT, rx).await {
        Ok(Ok((Ok(outcome), lock_guard, busy_guard))) => (outcome, lock_guard, busy_guard),
        Ok(Ok((Err(message), lock_guard, busy_guard))) => {
            drop(lock_guard);
            drop(busy_guard);
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"ok": false, "error": "update_failed", "message": message})),
            )
                .into_response();
        }
        Ok(Err(_)) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "ok": false,
                    "error": "update_failed",
                    "message": "update task exited unexpectedly",
                })),
            )
                .into_response();
        }
        Err(_) => {
            return error(
                StatusCode::GATEWAY_TIMEOUT,
                "operation_timeout",
                format!(
                    "update did not finish within {} s; it may still be completing in the background",
                    UPDATE_TIMEOUT.as_secs()
                ),
            );
        }
    };
    let InProcessUpdateOutcome {
        value: update,
        cli_exe,
        server_exe,
    } = outcome;
    let server = update["server_update"]["status"].as_str();
    if update.get("error").is_some() || matches!(server, Some("failed" | "unknown")) {
        let message = update["server_update"]["message"]
            .as_str()
            .or(update["message"].as_str())
            .unwrap_or("the update did not finish")
            .to_string();
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "error": "update_failed", "message": message, "update": update})),
        )
            .into_response();
    }
    let cli_staged = update["status"].as_str() == Some("staged");
    let server_staged = update["server_update"]["status"].as_str() == Some("staged");
    let target = update["server_update"]["latest_version"]
        .as_str()
        .or(update["latest_version"].as_str())
        .map(str::to_owned);
    let gateway_needs_restart = target.as_deref().is_some_and(|version| {
        meshy_dcc_updater::is_newer_version(version, &s.gateway.server_version)
    });
    if !cli_staged && !server_staged && !gateway_needs_restart {
        return Json(json!({"ok": true, "status": "up_to_date", "update": update})).into_response();
    }
    // Stopping a gateway an app started would stop that app's server.
    // Likewise, when only a sibling binary was staged while this gateway
    // already runs the target release, leave the running gateway alone.
    if !gateway_needs_restart || s.gateway.adapter_dcc.as_deref() != Some("gateway") {
        return Json(json!({
            "ok": true,
            "status": "staged",
            "started_by": s.gateway.adapter_dcc,
            "target_version": target,
            "update": update,
        }))
        .into_response();
    }
    let base_url = format!("http://127.0.0.1:{}", s.gateway.own_port);
    if let Err(err) =
        spawn_gateway_restart(&s, &base_url, cli_exe.as_deref(), server_exe.as_deref())
    {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "ok": false,
                "error": "restart_failed",
                "message": err,
                "target_version": target,
                "update": update,
            })),
        )
            .into_response();
    }
    (
        StatusCode::ACCEPTED,
        Json(
            json!({"ok": true, "status": "restarting", "target_version": target, "update": update}),
        ),
    )
        .into_response()
}

/// Start `meshy-dcc gateway restart` for this gateway, with its own idle
/// and network settings, in a process that outlives it. When `server_exe` was
/// resolved and staged, pass it via `--gateway-bin` so restart launches the
/// exact executable that received the staged update.
fn spawn_gateway_restart(
    s: &AdminState,
    base_url: &str,
    cli_exe: Option<&Path>,
    server_exe: Option<&Path>,
) -> Result<(), String> {
    let cli = cli_exe
        .map(Path::to_path_buf)
        .or_else(cli_path)
        .ok_or("meshy-dcc was not found next to the gateway")?;
    let idle = if s.gateway.gateway_persist {
        0
    } else {
        replacement_idle_timeout(
            "127.0.0.1",
            s.gateway.own_port,
            s.gateway.gateway_idle_timeout_secs,
        )
    };
    let (remote_host, remote_port) = s
        .remote_listener
        .map_or(("127.0.0.1".to_string(), 0), |addr| {
            (addr.ip().to_string(), addr.port())
        });
    let mut command = std::process::Command::new(&cli);
    command
        .args([
            "--output",
            "json",
            "--non-interactive",
            "--base-url",
            base_url,
        ])
        .args(["gateway", "restart", "--port"])
        .arg(s.gateway.own_port.to_string())
        .arg("--gateway-idle-timeout-secs")
        .arg(idle.to_string())
        .args(["--remote-host", &remote_host, "--remote-port"])
        .arg(remote_port.to_string())
        // The successor may wait out TCP TIME_WAIT on the port, as auto-start does.
        .args(["--wait-timeout-secs", "90"]);
    if let Some(server) = server_exe {
        command.arg("--gateway-bin").arg(server);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Its own process group, so stopping this gateway does not stop it.
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("could not run {}: {err}", cli.display()))?;
    // Reap it if this gateway outlives it.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Each field is optional; only the ones present change.
#[derive(Debug, Deserialize)]
pub struct SettingsBody {
    pub update_check: Option<bool>,
    pub telemetry: Option<bool>,
    /// The window's telemetry banner was dismissed.
    pub telemetry_notice_seen: Option<bool>,
}

/// `GET /admin/api/settings`: the user's preferences shared with the CLI.
/// `telemetry` is the saved choice; `telemetry_off_reason` names what turns it
/// off regardless of it (`DO_NOT_TRACK`, `MESHY_DCC_TELEMETRY`, `ci`, ...).
pub async fn handle_settings() -> Response {
    let snapshot = tokio::task::spawn_blocking(|| {
        use crate::gateway::telemetry;
        let off_reason = telemetry::disabled_reason().filter(|reason| *reason != "setting");
        json!({
            "update_check": meshy_dcc_updater::settings::update_check_enabled(),
            "telemetry": meshy_dcc_updater::settings::get_bool(telemetry::SETTING, true),
            "telemetry_off_reason": off_reason,
            "telemetry_notice": telemetry::enabled() && !telemetry::notice_seen("window"),
            "telemetry_docs": telemetry::DOCS_URL,
        })
    })
    .await;
    match snapshot {
        Ok(value) => Json(value).into_response(),
        Err(err) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "settings_read_failed",
            format!("{err}"),
        ),
    }
}

/// `PUT /admin/api/settings`
pub async fn handle_settings_update(Json(body): Json<SettingsBody>) -> Response {
    if body.telemetry == Some(false) {
        crate::gateway::telemetry::note_opt_out();
    }
    let result = tokio::task::spawn_blocking(move || {
        use crate::gateway::telemetry;
        let mut result = Ok(());
        if let Some(on) = body.update_check {
            result = result.and(meshy_dcc_updater::settings::set_update_check(on));
        }
        if let Some(on) = body.telemetry {
            result = result.and(telemetry::set_enabled(on));
        }
        // Choosing either way also answers the banner.
        if body.telemetry_notice_seen == Some(true) || body.telemetry.is_some() {
            telemetry::mark_notice("window");
        }
        result
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|r| r);
    match result {
        Ok(()) => handle_settings().await,
        Err(err) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "settings_write_failed",
            format!("{err:#}"),
        ),
    }
}

/// `GET /admin/api/telemetry/preview`: the request the next rollup would
/// send. Nothing is sent.
pub async fn handle_telemetry_preview(
    axum::extract::State(s): axum::extract::State<super::super::state::AdminState>,
) -> Response {
    use crate::gateway::telemetry;
    let (enabled, disabled_reason) =
        tokio::task::spawn_blocking(|| (telemetry::enabled(), telemetry::disabled_reason()))
            .await
            .unwrap_or((false, Some("join_error")));
    let requests = telemetry::preview(&s, telemetry::now_ms()).await;
    Json(json!({
        "enabled": enabled,
        "disabled_reason": disabled_reason,
        "requests": requests,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn picker_deadline_and_shutdown_discard_pending_selections() {
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let (result, receiver) = tokio::sync::oneshot::channel();
        let outcome = wait_for_picker(stopping.clone(), Duration::from_millis(5), async {
            receiver.await.unwrap()
        })
        .await;
        assert!(matches!(outcome, Outcome::Unavailable));
        assert!(result.send(Outcome::Picked("late".into())).is_err());

        let (result, receiver) = tokio::sync::oneshot::channel();
        let waiting = wait_for_picker(stopping, Duration::from_secs(10), async {
            receiver.await.unwrap()
        });
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("returned before shutdown"),
            _ = std::future::ready(()) => {}
        }
        stop.send_replace(true);
        assert!(result.send(Outcome::Picked("late".into())).is_ok());
        assert!(matches!(waiting.await, Outcome::Unavailable));
    }

    #[test]
    fn ids_are_plain_names() {
        assert!(valid_id("blender"));
        assert!(valid_id("substance3d_designer"));
        assert!(valid_id("claude-code"));
        assert!(!valid_id("*"));
        assert!(!valid_id("--execute"));
        assert!(!valid_id("../x"));
        assert!(!valid_id(""));
    }
}
