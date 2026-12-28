//! Import through the connector's declared scene import (`scene_import`):
//! capability declarations, request checks, idempotency, results and
//! read-back, conflict resolution, staging cleanup and auto-launch.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use meshy_dcc_transport::discovery::types::{ServiceEntry, ServiceStatus};

use super::testing::{MockAnswer, MockRedeemer, gateway_state, send, spawn, ticket};
use super::types::AssetSource;
use super::{
    AssetFetcher, GatewayImportHost, HostError, ImportHost, ImportService, IndexedTool,
    InstalledDccInfo, dcc_key, import_routes,
};
use crate::gateway::state::GatewayState;

#[path = "launch_account_tests.rs"]
mod launch_account_tests;
#[cfg(unix)]
#[path = "running_host_tests.rs"]
mod running_host_tests;

const PREFIX: &str = "/imports";

// ── Fixtures ────────────────────────────────────────────────────────────────

/// A `scene_import` declaration as a connector writes it.
fn declaration(dcc: &str, formats: &[&str], animation: bool, project_options: bool) -> Value {
    json!({
        "version": 1,
        "skill": format!("{dcc}-import-to-scene"),
        "tool": format!("{dcc}_import_to_scene__import_to_scene"),
        "formats": formats,
        "accepts_animation": animation,
        "max_file_size_mb": 64,
        "supports_project_open_options": project_options,
    })
}

/// A tool result as `skill_success` returns it, carrying `ImportToSceneResult`.
fn imported(nodes: &[&str]) -> Value {
    json!({
        "success": true,
        "message": format!("Imported {} node(s)", nodes.len()),
        "context": {
            "success": true,
            "imported_nodes": nodes,
            "warnings": [],
            "extra": {}
        }
    })
}

fn mcp_text(body: &Value, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": body.to_string()}], "isError": is_error})
}

type Respond = Arc<dyn Fn(&str, &Value) -> Value + Send + Sync>;

/// A connector's MCP endpoint that records every `tools/call`.
struct Adapter {
    port: u16,
    import_timeout_ms: Arc<Mutex<Option<u64>>>,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Adapter {
    /// Arguments of every call to `tool`.
    fn calls_to(&self, tool: &str) -> Vec<Value> {
        self.calls
            .lock()
            .iter()
            .filter(|(name, _)| name == tool)
            .map(|(_, args)| args.clone())
            .collect()
    }

    fn import_calls(&self) -> Vec<Value> {
        self.calls
            .lock()
            .iter()
            .filter(|(name, _)| name != "load_skill")
            .map(|(_, args)| args.clone())
            .collect()
    }
}

/// `respond(tool, arguments)` answers every call except `load_skill`; an
/// import call waits `delay` first. Indexed tools arrive on the REST call
/// endpoint, which answers the tool's own result as `output`, or the
/// [`rest_answer`] a respond function returns.
async fn adapter(respond: Respond, delay: Option<Duration>) -> Adapter {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let import_timeout_ms = Arc::new(Mutex::new(None));
    let rest_timeout = import_timeout_ms.clone();
    let mcp_timeout = import_timeout_ms.clone();
    let seen = calls.clone();
    let rest_seen = calls.clone();
    let rest_respond = respond.clone();
    let (port, stop) = spawn(
        Router::new()
            .route("/health", get(|| async { "ok" }))
            .route(
                "/v1/readyz",
                get(|| async {
                    axum::Json(json!({"ready": true, "readiness": {
                        "process": true, "dcc": true, "skill_catalog": true, "dispatcher": true,
                    }}))
                }),
            )
            .route(
                "/v1/call",
                post(
                    move |headers: axum::http::HeaderMap, axum::Json(call): axum::Json<Value>| {
                        *rest_timeout.lock() =
                            meshy_dcc_jsonrpc::timeout_ms_from_meta(call.get("meta"));
                        let seen = rest_seen.clone();
                        let respond = rest_respond.clone();
                        async move {
                            let tool = call["tool_slug"].as_str().unwrap_or("").to_string();
                            let args = call.get("arguments").cloned().unwrap_or_else(|| json!({}));
                            seen.lock().push((tool.clone(), args.clone()));
                            if let Some(delay) = delay {
                                tokio::time::sleep(delay).await;
                            }
                            let result = respond(&tool, &args);
                            let request_id = headers
                                .get("x-request-id")
                                .and_then(|value| value.to_str().ok())
                                .unwrap_or_default()
                                .to_string();
                            if let Some(status) = result.get(REST_STATUS).and_then(Value::as_u64) {
                                let status =
                                    axum::http::StatusCode::from_u16(status as u16).unwrap();
                                let body = match result[REST_BODY].clone() {
                                    Value::String(raw) => raw,
                                    mut body => {
                                        body["request_id"] = json!(request_id);
                                        body.to_string()
                                    }
                                };
                                return (status, body).into_response();
                            }
                            let output = result["content"][0]["text"]
                                .as_str()
                                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                                .unwrap_or(result);
                            axum::Json(json!({
                                "slug": tool,
                                "output": output,
                                "validation_skipped": false,
                                "request_id": request_id,
                            }))
                            .into_response()
                        }
                    },
                ),
            )
            .route(
                "/mcp",
                post(move |axum::Json(rpc): axum::Json<Value>| {
                    *mcp_timeout.lock() =
                        meshy_dcc_jsonrpc::timeout_ms_from_meta(rpc.pointer("/params/_meta"));
                    let seen = seen.clone();
                    let respond = respond.clone();
                    async move {
                        let id = rpc.get("id").cloned().unwrap_or(json!(1));
                        let tool = rpc
                            .pointer("/params/name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let args = rpc
                            .pointer("/params/arguments")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        seen.lock().push((tool.clone(), args.clone()));
                        let result = if tool == "load_skill" {
                            mcp_text(&json!({"loaded": true}), false)
                        } else {
                            if let Some(delay) = delay {
                                tokio::time::sleep(delay).await;
                            }
                            respond(&tool, &args)
                        };
                        axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result}))
                    }
                }),
            ),
    )
    .await;
    Adapter {
        port,
        import_timeout_ms,
        calls,
        _stop: stop,
    }
}

const REST_STATUS: &str = "__rest_status";
const REST_BODY: &str = "__rest_body";

/// A REST call answer with `status` and `body`: a raw string, or a JSON
/// error the endpoint stamps with the call's `request_id`.
fn rest_answer(status: u16, body: Value) -> Value {
    json!({REST_STATUS: status, REST_BODY: body})
}

/// Index `dcc`'s declared import tool on `instance_id` as loaded, as the
/// gateway does once the skill is loaded: the import then goes through
/// `call_service`.
fn index_import_tool(gs: &GatewayState, dcc: &str, instance_id: &str) {
    use crate::gateway::capability::{CapabilityRecord, InstanceFingerprint, tool_slug};

    let uuid = Uuid::parse_str(instance_id).unwrap();
    let tool = format!("{dcc}_import_to_scene__import_to_scene");
    gs.capability_index.upsert_instance(
        uuid,
        vec![CapabilityRecord::new(
            tool_slug(dcc, &uuid, &tool),
            tool.clone(),
            tool,
            Some(format!("{dcc}-import-to-scene")),
            "Import a file into the scene",
            Vec::new(),
            dcc.into(),
            uuid,
            true,
            true,
            None,
        )],
        InstanceFingerprint(1),
    );
}

/// An adapter whose import tool reports `nodes` as imported.
async fn importing_adapter(nodes: &'static [&'static str]) -> Adapter {
    adapter(
        Arc::new(move |_, _| mcp_text(&imported(nodes), false)),
        None,
    )
    .await
}

/// Register a live `dcc` instance served by `port`, registered `age` ago,
/// with `scene_import` set to `declaration` (absent when `None`).
fn register(
    gs: &GatewayState,
    dcc: &str,
    port: u16,
    declaration: Option<Value>,
    age: Duration,
) -> String {
    let mut entry = ServiceEntry::new(dcc, "127.0.0.1", port);
    entry.version = Some("1.0".into());
    entry.adapter_version = Some("0.2.0".into());
    entry.display_name = Some(format!("{dcc}-{port}"));
    entry
        .metadata
        .insert("mcp_url".into(), format!("http://127.0.0.1:{port}/mcp"));
    let mut capabilities = json!({"other": {"kept": true}});
    if let Some(declaration) = declaration {
        capabilities["scene_import"] = declaration;
    }
    entry.extras.insert("capabilities".into(), capabilities);
    entry.registered_at = SystemTime::now() - age;
    let id = entry.instance_id.to_string();
    gs.registry.register(entry).expect("register");
    id
}

/// Replace the `scene_import` declaration of the registered `instance_id`.
fn declare(gs: &GatewayState, instance_id: &str, declaration: Value) {
    let uuid = Uuid::parse_str(instance_id).unwrap();
    let mut entry = gs
        .registry
        .list_all()
        .into_iter()
        .find(|entry| entry.instance_id == uuid)
        .expect("registered instance");
    entry.extras.insert(
        "capabilities".into(),
        json!({"other": {"kept": true}, "scene_import": declaration}),
    );
    gs.registry.register(entry).expect("re-register");
}

const OLD: Duration = Duration::from_secs(120);

fn zip_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, bytes) in files {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }
    buf.into_inner()
}

/// The mock CDN: counts downloads of every path.
struct Cdn {
    port: u16,
    downloads: Arc<AtomicUsize>,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Cdn {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

async fn cdn() -> Cdn {
    let downloads = Arc::new(AtomicUsize::new(0));
    let count = downloads.clone();
    let files: Vec<(&'static str, Vec<u8>)> = vec![
        ("/hero.glb", b"glTF\x02\x00\x00\x00hero-bytes".to_vec()),
        (
            "/two-fbx.zip",
            zip_bytes(&[("a.fbx", b"fbx-a"), ("b.fbx", b"fbx-b")]),
        ),
        (
            "/glb-only.zip",
            zip_bytes(&[("model.glb", b"glTF"), ("model.png", b"png")]),
        ),
        (
            "/textured.zip",
            zip_bytes(&[
                ("Golem.fbx", b"fbx-bytes"),
                ("Golem.png", b"base"),
                ("Golem_normal.png", b"normal"),
                ("Golem_metallic.png", b"metallic"),
                ("Golem_roughness.png", b"roughness"),
            ]),
        ),
        // USDZ and 3MF are zip containers themselves.
        (
            "/model.usdz",
            zip_bytes(&[("model.usdc", b"PXR-USDC"), ("tex/a.png", b"png")]),
        ),
        (
            "/print.3mf",
            zip_bytes(&[
                ("3D/3dmodel.model", b"<model/>"),
                ("[Content_Types].xml", b"<x/>"),
            ]),
        ),
    ];
    let mut router = Router::new();
    for (path, bytes) in files {
        let count = count.clone();
        router = router.route(
            path,
            get(move || {
                count.fetch_add(1, Ordering::SeqCst);
                let bytes = bytes.clone();
                async move { bytes }
            }),
        );
    }
    let (port, stop) = spawn(router).await;
    Cdn {
        port,
        downloads,
        _stop: stop,
    }
}

fn installed(hosts: Vec<InstalledDccInfo>) -> Arc<dyn Fn() -> Vec<InstalledDccInfo> + Send + Sync> {
    Arc::new(move || hosts.clone())
}

fn service_for(gs: &GatewayState, cdn: &Cdn, staging: &Path) -> ImportService {
    let host = GatewayImportHost::new(gs.clone()).with_installed_hosts(installed(Vec::new()));
    ImportService::new(Arc::new(host), fetcher(cdn, staging))
}

fn fetcher(cdn: &Cdn, staging: &Path) -> AssetFetcher {
    AssetFetcher::for_loopback_test(
        vec!["127.0.0.1".to_string()],
        Some(vec![cdn.port]),
        staging.to_path_buf(),
        1024 * 1024,
        2 * 1024 * 1024,
    )
}

fn routes(service: &ImportService) -> Router {
    Router::new().nest(PREFIX, import_routes(service.clone(), PREFIX, None))
}

async fn post_import(app: &Router, body: Value) -> (u16, Value) {
    send(app, Method::POST, &format!("{PREFIX}/import"), Some(&body)).await
}

async fn get_job(app: &Router, job_id: &str) -> (u16, Value) {
    send(app, Method::GET, &format!("{PREFIX}/jobs/{job_id}"), None).await
}

async fn resolve(app: &Router, job_id: &str, body: Value) -> (u16, Value) {
    send(
        app,
        Method::POST,
        &format!("{PREFIX}/jobs/{job_id}/resolve"),
        Some(&body),
    )
    .await
}

/// Poll a job until it leaves `running`.
async fn settle(app: &Router, job_id: &str) -> Value {
    for _ in 0..400 {
        let (status, job) = get_job(app, job_id).await;
        assert_eq!(status, 200, "{job}");
        if job["status"] != "running" {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("job {job_id} did not settle");
}

/// Directories under the staging root.
fn staged_dirs(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

fn set_mtime(path: &Path, age: Duration) {
    super::staging::set_mtime(path, age);
}

// ── Declarations and targets ────────────────────────────────────────────────

#[tokio::test]
async fn targets_list_every_instance_with_its_declared_import_support() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let declared = register(
        &gs,
        "blender",
        41001,
        Some(declaration(
            "blender",
            &["FBX", " glb", "fbx", "obj"],
            true,
            false,
        )),
        OLD,
    );
    let legacy = ServiceEntry::new("maya", "127.0.0.1", 41002).with_adapter_version("0.1.4");
    let old = legacy.instance_id.to_string();
    gs.registry.register(legacy).unwrap();
    let unsupported = register(&gs, "openscad", 41003, Some(json!(false)), OLD);
    let newer = register(
        &gs,
        "houdini",
        41004,
        Some(json!({"version": 2, "skill": "s", "tool": "t", "formats": ["glb"]})),
        OLD,
    );
    let invalid = register(
        &gs,
        "zbrush",
        41005,
        Some(json!({"skill": "s", "tool": "t", "formats": ["obj", "zip"]})),
        OLD,
    );
    let app = routes(&service_for(&gs, &cdn, staging.path()));

    let (status, body) = send(&app, Method::GET, &format!("{PREFIX}/targets"), None).await;
    assert_eq!(status, 200);
    assert_eq!(body["protocol_version"], 2);
    assert!(body["install_commands"].is_array(), "{body}");
    let instances = body["instances"].as_array().unwrap();
    assert_eq!(instances.len(), 5, "every live instance is listed");
    let find = |id: &str| {
        instances
            .iter()
            .find(|row| row["instance_id"] == id)
            .unwrap_or_else(|| panic!("{id} missing from {body}"))
            .clone()
    };

    let row = find(&declared);
    assert_eq!(row["import_supported"], true);
    assert_eq!(row["unsupported_reason"], Value::Null);
    assert_eq!(row["upgrade_command"], Value::Null);
    assert_eq!(
        row["import_contract"],
        json!({
            "formats": ["fbx", "glb", "obj"],
            "accepts_animation": true,
            "max_file_size_mb": 64,
            "supports_project_open_options": false
        })
    );
    assert!(row.get("transport").is_none());

    for (id, reason) in [
        (&old, "adapter_upgrade_required"),
        (&unsupported, "import_not_supported"),
        (&newer, "core_upgrade_required"),
        (&invalid, "adapter_capability_invalid"),
    ] {
        let row = find(id);
        assert_eq!(row["import_supported"], false, "{row}");
        assert_eq!(row["unsupported_reason"], reason, "{row}");
        assert_eq!(row["import_contract"], Value::Null, "{row}");
    }
    assert_eq!(
        find(&old)["upgrade_command"],
        "meshy-dcc install --dcc-type maya --execute"
    );
    assert_eq!(
        find(&invalid)["upgrade_command"],
        "meshy-dcc install --dcc-type zbrush --execute"
    );
    assert_eq!(find(&unsupported)["upgrade_command"], Value::Null);
    assert_eq!(find(&newer)["upgrade_command"], Value::Null);
}

/// A connector declares `scene_import` on its first heartbeat after it
/// registers. Until then the instance is listed as starting, not as one that
/// needs an upgrade, and `/targets` does not wait for the heartbeat.
#[tokio::test]
async fn a_just_registered_instance_without_a_declaration_is_starting() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let fresh = register(&gs, "blender", 41011, None, Duration::ZERO);
    let app = routes(&service_for(&gs, &cdn, staging.path()));

    let started = Instant::now();
    let (_, body) = send(&app, Method::GET, &format!("{PREFIX}/targets"), None).await;
    assert!(started.elapsed() < Duration::from_secs(1));
    let row = &body["instances"][0];
    assert_eq!(row["instance_id"], fresh);
    assert_eq!(row["status"], "booting", "{row}");
    assert_eq!(row["import_supported"], false, "{row}");
    assert_eq!(row["unsupported_reason"], Value::Null, "{row}");
    assert_eq!(row["upgrade_command"], Value::Null, "{row}");
}

/// An import sent to an instance that has not declared yet is accepted at
/// once and waits for the declaration in the job.
#[tokio::test]
async fn an_import_to_a_starting_instance_waits_for_its_declaration_in_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = importing_adapter(&["Hero"]).await;
    let id = register(&gs, "blender", adapter.port, None, Duration::ZERO);
    let app = routes(&service_for(&gs, &cdn, staging.path()));

    let started = Instant::now();
    let (status, accepted) = post_import(
        &app,
        json!({"dcc_type": "blender", "url": cdn.url("/hero.glb"), "format": "glb"}),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["stage"], "launching_host");
    let job_id = accepted["job_id"].as_str().unwrap().to_string();

    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, job) = get_job(&app, &job_id).await;
    assert_eq!(job["status"], "running", "{job}");
    assert_eq!(job["stage"], "launching_host", "{job}");
    assert_eq!(
        job["instance_id"], id,
        "the job names the instance it waits for"
    );
    assert_eq!(cdn.downloads.load(Ordering::SeqCst), 0);

    declare(&gs, &id, declaration("blender", &["glb"], false, false));
    let job = settle(&app, &job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["instance_id"], id);
    assert_eq!(adapter.import_calls().len(), 1);
}

/// A starting instance that closes while its import waits for the
/// declaration ends the job at once as offline, not after the launch wait.
#[tokio::test]
async fn a_starting_instance_that_closes_ends_its_waiting_job_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = importing_adapter(&["Hero"]).await;
    let id = register(&gs, "blender", adapter.port, None, Duration::ZERO);
    let app = routes(&service_for(&gs, &cdn, staging.path()));
    let (status, accepted) = post_import(
        &app,
        json!({"dcc_type": "blender", "instance_id": id, "url": cdn.url("/hero.glb"), "format": "glb"}),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["stage"], "launching_host");
    gs.registry
        .deregister(&meshy_dcc_transport::discovery::types::ServiceKey {
            dcc_type: "blender".into(),
            instance_id: Uuid::parse_str(&id).unwrap(),
        })
        .unwrap();
    let started = Instant::now();
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "instance_offline", "{job}");
    assert_eq!(job["retryable"], true);
    assert!(adapter.import_calls().is_empty());
}

/// A declared tool the gateway has indexed goes through the gateway's call
/// path: an instance another client holds a lease on is not imported into.
#[tokio::test]
async fn an_indexed_import_tool_respects_instance_leases() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let blender = importing_adapter(&["Hero"]).await;
    let id = register(
        &gs,
        "blender",
        blender.port,
        Some(declaration("blender", &["glb"], false, false)),
        OLD,
    );
    let uuid = Uuid::parse_str(&id).unwrap();
    index_import_tool(&gs, "blender", &id);
    let mut entry = gs
        .registry
        .list_all()
        .into_iter()
        .find(|entry| entry.instance_id == uuid)
        .unwrap();
    entry.lease_owner = Some("agent-7".into());
    entry.lease_expires_at = Some(SystemTime::now() + Duration::from_secs(600));
    gs.registry.register(entry.clone()).unwrap();
    let app = routes(&service_for(&gs, &cdn, staging.path()));
    let body = json!({"dcc_type": "blender", "url": cdn.url("/hero.glb"), "format": "glb"});

    let (status, accepted) = post_import(&app, body.clone()).await;
    assert_eq!(status, 202, "{accepted}");
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["code"], "import_failed", "{job}");
    assert_eq!(job["retryable"], false);
    assert!(
        blender.import_calls().is_empty(),
        "the leased instance was not called"
    );
    assert!(
        blender.calls_to("load_skill").is_empty(),
        "the tool was already loaded"
    );

    entry.lease_owner = None;
    entry.lease_expires_at = None;
    gs.registry.register(entry).unwrap();
    let (_, accepted) = post_import(&app, body).await;
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["readback"]["imported_nodes"], json!(["Hero"]));
    assert_eq!(blender.import_calls().len(), 1);
}

#[tokio::test]
async fn a_modern_instance_that_never_declares_can_retry_without_upgrading() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = importing_adapter(&["Hero"]).await;
    // Registered long enough ago that its grace period ends during the job.
    let id = register(
        &gs,
        "maya",
        adapter.port,
        None,
        Duration::from_millis(9_000),
    );
    let app = routes(&service_for(&gs, &cdn, staging.path()));

    let (status, accepted) = post_import(
        &app,
        json!({"dcc_type": "maya", "url": cdn.url("/hero.glb"), "format": "fbx"}),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "launch_timeout", "{job}");
    assert_eq!(job["stage"], "launching_host", "{job}");
    assert_eq!(job["instance_id"], id, "{job}");
    assert_eq!(job["retryable"], true);
    assert_eq!(job["command"], Value::Null);
    assert!(adapter.import_calls().is_empty());
    assert_eq!(cdn.downloads.load(Ordering::SeqCst), 0);
}

/// A starting instance that declares other formats ends the job with
/// `unsupported_format` and names itself, so the website can send again to
/// the same instance in a format it takes.
#[tokio::test]
async fn a_starting_instance_without_the_format_names_itself_in_the_failure() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = importing_adapter(&["Hero"]).await;
    let id = register(&gs, "blender", adapter.port, None, Duration::ZERO);
    let app = routes(&service_for(&gs, &cdn, staging.path()));

    let (status, accepted) = post_import(
        &app,
        json!({"dcc_type": "blender", "url": cdn.url("/hero.glb"), "format": "glb"}),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    declare(
        &gs,
        &id,
        declaration("blender", &["fbx", "obj"], false, false),
    );
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["code"], "unsupported_format", "{job}");
    assert_eq!(job["stage"], "launching_host", "{job}");
    assert_eq!(job["instance_id"], id, "{job}");
    assert_eq!(job["supported_formats"], json!(["fbx", "obj"]));
    assert!(adapter.import_calls().is_empty());
}

// ── The import request sent to the connector ────────────────────────────────

#[tokio::test]
async fn local_imports_pass_meshy_archive_textures_by_channel() {
    // The local import service (management page, CLI, links), with no
    // website surface installed.
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let blender = importing_adapter(&["Golem"]).await;
    register(
        &gs,
        "blender",
        blender.port,
        Some(declaration("blender", &["glb", "fbx"], false, false)),
        OLD,
    );
    let app = routes(&service_for(&gs, &cdn, staging.path()));

    let (status, accepted) = post_import(
        &app,
        json!({"dcc_type": "blender", "url": cdn.url("/textured.zip"), "format": "fbx"}),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok", "{job}");

    let calls = blender.import_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let descriptor = &calls[0]["descriptor"];
    let model = descriptor["variants"][0]["local_path"].as_str().unwrap();
    assert!(model.ends_with("Golem.fbx"), "{model}");
    let textures = descriptor["extra"]["textures"]
        .as_object()
        .unwrap_or_else(|| panic!("no texture channels in {descriptor}"));
    let named: Vec<(&str, &str)> = textures
        .iter()
        .map(|(channel, path)| {
            let path = Path::new(path.as_str().unwrap());
            assert!(path.is_absolute(), "{path:?}");
            (
                channel.as_str(),
                path.file_name().unwrap().to_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        named,
        [
            ("base_color", "Golem.png"),
            ("metallic", "Golem_metallic.png"),
            ("normal", "Golem_normal.png"),
            ("roughness", "Golem_roughness.png"),
        ]
    );
}

#[tokio::test]
async fn the_import_calls_the_declared_tool_with_a_standard_request() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let blender = importing_adapter(&["Hero"]).await;
    register(
        &gs,
        "blender",
        blender.port,
        Some(declaration("blender", &["glb", "fbx"], true, false)),
        OLD,
    );
    let painter = importing_adapter(&["Hero_texture_set"]).await;
    register(
        &gs,
        "substance3d_painter",
        painter.port,
        Some(declaration("painter", &["glb"], false, true)),
        OLD,
    );
    let app = routes(&service_for(&gs, &cdn, staging.path()));

    let (status, accepted) = post_import(
        &app,
        json!({
            "dcc_type": "blender", "url": cdn.url("/hero.glb"), "format": "glb",
            "name": "Hero", "animation": true, "conflict_policy": "import_resource"
        }),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok", "{job}");

    assert_eq!(
        blender.calls_to("load_skill")[0]["skill_name"],
        "blender-import-to-scene"
    );
    let calls = blender.calls_to("blender_import_to_scene__import_to_scene");
    assert_eq!(calls.len(), 1, "{:?}", blender.calls.lock());
    let args = &calls[0];
    let mut keys: Vec<&String> = args.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["descriptor", "extra", "material_mode"], "{args}");
    assert_eq!(args["material_mode"], "as_authored");
    assert_eq!(args["extra"], json!({"animation": true}));
    let descriptor = &args["descriptor"];
    assert_eq!(descriptor["asset_id"], "Hero");
    assert_eq!(descriptor["extra"]["display_name"], "Hero");
    let variants = descriptor["variants"].as_array().unwrap();
    assert_eq!(variants.len(), 1);
    assert_eq!(variants[0]["format"], "glb");
    assert_eq!(variants[0]["preferred"], true);
    let local = variants[0]["local_path"].as_str().unwrap();
    assert!(local.ends_with("Hero.glb"), "{local}");

    // The conflict policy reaches only a connector that takes it.
    let (status, accepted) = post_import(
        &app,
        json!({
            "dcc_type": "substance3d_painter", "url": cdn.url("/hero.glb"),
            "format": "glb", "conflict_policy": "import_resource"
        }),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok", "{job}");
    let args = &painter.calls_to("painter_import_to_scene__import_to_scene")[0];
    assert_eq!(args["extra"], json!({"conflict_policy": "import_resource"}));
    assert!(
        args["descriptor"]["asset_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
}

#[tokio::test]
async fn frame_rate_and_sim_ready_are_unknown_fields() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let app = routes(&service_for(&gs, &cdn, staging.path()));
    for (field, value) in [("frame_rate", json!(30)), ("sim_ready", json!(true))] {
        let mut body = json!({"dcc_type": "blender", "url": cdn.url("/hero.glb"), "format": "glb"});
        body[field] = value;
        let (status, error) = post_import(&app, body).await;
        assert_eq!(status, 400, "{field}: {error}");
        assert_eq!(error["code"], "unknown_field", "{field}: {error}");
        assert_eq!(error["retryable"], false, "{field}: {error}");
    }
}

#[tokio::test]
async fn bodies_that_are_not_json_objects_get_a_json_error() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let app = routes(&service_for(&gs, &cdn, staging.path()));
    let raw = |path: &str, content_type: Option<&str>, body: &str| {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(format!("{PREFIX}{path}"))
            .header(header::HOST, "127.0.0.1:19765");
        if let Some(content_type) = content_type {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }
        let mut request = builder.body(Body::from(body.to_string())).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                50_000,
            ))));
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status().as_u16();
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    for (path, content_type, body, code) in [
        (
            "/import",
            Some("application/json"),
            "not json",
            "invalid_payload",
        ),
        (
            "/import",
            Some("application/json"),
            "[1]",
            "invalid_payload",
        ),
        ("/import", Some("text/plain"), "{}", "invalid_payload"),
        ("/import", None, "{}", "invalid_payload"),
        (
            "/jobs/job-x/resolve",
            Some("application/json"),
            "not json",
            "invalid_payload",
        ),
        (
            "/jobs/job-x/resolve",
            Some("application/json"),
            r#"{"conflict_policy":"cancel","x":1}"#,
            "unknown_field",
        ),
    ] {
        let (status, error) = raw(path, content_type, body).await;
        assert_eq!(status, 400, "{path} {content_type:?} {body}: {error}");
        assert_eq!(error["status"], "error", "{path} {body}: {error}");
        assert_eq!(error["code"], code, "{path} {body}: {error}");
        assert_eq!(error["retryable"], false, "{path} {body}: {error}");
    }
}

#[tokio::test]
async fn format_and_animation_are_checked_against_the_declaration_before_downloading() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = importing_adapter(&["Hero"]).await;
    register(
        &gs,
        "zbrush",
        adapter.port,
        Some(declaration("zbrush", &["obj"], false, false)),
        OLD,
    );
    let app = routes(&service_for(&gs, &cdn, staging.path()));
    let body = |format: &str, animation: bool| {
        json!({
            "dcc_type": "zbrush", "url": cdn.url("/hero.glb"),
            "format": format, "animation": animation
        })
    };

    let (status, error) = post_import(&app, body("zip", false)).await;
    assert_eq!(
        (status, error["code"].clone()),
        (400, json!("invalid_format"))
    );

    let (status, error) = post_import(&app, body("glb", false)).await;
    assert_eq!(status, 422, "{error}");
    assert_eq!(error["code"], "unsupported_format");
    assert_eq!(error["supported_formats"], json!(["obj"]));
    assert_eq!(error["retryable"], true);

    let (status, error) = post_import(&app, body("obj", true)).await;
    assert_eq!(status, 422, "{error}");
    assert_eq!(error["code"], "animation_not_supported");
    assert_eq!(error["retryable"], false);

    assert_eq!(cdn.downloads.load(Ordering::SeqCst), 0);
    assert!(adapter.import_calls().is_empty());
}

#[tokio::test]
async fn an_instance_that_cannot_import_is_refused_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    gs.registry
        .register(ServiceEntry::new("maya", "127.0.0.1", 41021).with_adapter_version("0.1.4"))
        .unwrap();
    register(&gs, "openscad", 41022, Some(json!(false)), OLD);
    register(
        &gs,
        "houdini",
        41023,
        Some(json!({"version": 9, "skill": "s", "tool": "t", "formats": ["glb"]})),
        OLD,
    );
    register(
        &gs,
        "blender",
        41024,
        Some(json!({"skill": "", "tool": "t", "formats": ["glb"]})),
        OLD,
    );
    let app = routes(&service_for(&gs, &cdn, staging.path()));
    for (dcc, code, command) in [
        (
            "maya",
            "adapter_upgrade_required",
            json!("meshy-dcc install --dcc-type maya --execute"),
        ),
        ("openscad", "import_not_supported", Value::Null),
        ("houdini", "core_upgrade_required", Value::Null),
        (
            "blender",
            "adapter_capability_invalid",
            json!("meshy-dcc install --dcc-type blender --execute"),
        ),
    ] {
        let (status, error) = post_import(
            &app,
            json!({"dcc_type": dcc, "url": cdn.url("/hero.glb"), "format": "glb"}),
        )
        .await;
        assert_eq!(status, 409, "{dcc}: {error}");
        assert_eq!(error["code"], code, "{dcc}: {error}");
        assert_eq!(error["retryable"], false, "{dcc}: {error}");
        assert_eq!(
            error.get("command").cloned().unwrap_or(Value::Null),
            command,
            "{dcc}"
        );
    }
    assert_eq!(cdn.downloads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn sync_errors_say_whether_retrying_can_help() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    register(
        &gs,
        "houdini",
        41031,
        Some(declaration("houdini", &["glb"], false, false)),
        OLD,
    );
    register(&gs, "houdini", 41032, None, OLD);
    let host = GatewayImportHost::new(gs.clone()).with_installed_hosts(installed(vec![
        InstalledDccInfo {
            dcc_type: "blender".into(),
            display_name: "Blender".into(),
            adapter_version: Some("0.2.0".into()),
            per_project: false,
            can_auto_launch: true,
            installed: true,
            ..InstalledDccInfo::default()
        },
        InstalledDccInfo {
            dcc_type: "unity".into(),
            display_name: "Unity".into(),
            adapter_version: Some("0.2.0".into()),
            per_project: true,
            can_auto_launch: false,
            installed: true,
            ..InstalledDccInfo::default()
        },
    ]));
    let service = ImportService::new(Arc::new(host), fetcher(&cdn, staging.path()));
    let app = routes(&service);
    let body = |dcc: &str, extra: Value| {
        let mut body = json!({"dcc_type": dcc, "url": cdn.url("/hero.glb"), "format": "glb"});
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        body
    };
    for (request, status, code, retryable) in [
        (
            body("blender", json!({"name": "../x"})),
            400,
            "invalid_name",
            false,
        ),
        (
            body("houdini", json!({"instance_id": "ffffffff"})),
            404,
            "instance_not_found",
            true,
        ),
        (body("houdini", json!({})), 409, "ambiguous_instance", true),
        (body("blender", json!({})), 409, "host_not_running", true),
        (
            body("unity", json!({})),
            409,
            "project_host_not_running",
            false,
        ),
        (
            body("cinema4d", json!({})),
            404,
            "adapter_not_installed",
            false,
        ),
    ] {
        let (got, error) = post_import(&app, request.clone()).await;
        assert_eq!(got, status, "{request}: {error}");
        assert_eq!(error["code"], code, "{request}: {error}");
        assert_eq!(error["retryable"], retryable, "{request}: {error}");
    }

    // A connector the catalog publishes comes with its install command.
    let (status, error) = post_import(&app, body("maya", json!({}))).await;
    assert_eq!(status, 404, "{error}");
    assert_eq!(error["code"], "adapter_not_installed");
    if super::catalog::ConnectorCatalog::bundled()
        .host("maya")
        .is_some_and(|host| host.available_here)
    {
        assert_eq!(
            error["command"],
            "meshy-dcc install --dcc-type maya --execute"
        );
    }

    // Candidates carry everything a picker shows.
    let (_, error) = post_import(&app, body("houdini", json!({}))).await;
    let candidates = error["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    for candidate in candidates {
        let mut keys: Vec<&str> = candidate
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "adapter_version",
                "dcc_type",
                "display_name",
                "host_version",
                "import_supported",
                "instance_id",
                "instance_short",
                "status",
                "unsupported_reason",
                "upgrade_command"
            ],
            "{candidate}"
        );
    }

    // Job lookups.
    let (status, error) = get_job(&app, "job-missing").await;
    assert_eq!((status, error["retryable"].clone()), (404, json!(false)));
}

// ── Idempotency ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_same_request_id_returns_the_same_job() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = importing_adapter(&["Hero"]).await;
    let id = register(
        &gs,
        "blender",
        adapter.port,
        Some(declaration("blender", &["glb"], false, false)),
        OLD,
    );
    let app = routes(&service_for(&gs, &cdn, staging.path()));
    let body = json!({
        "request_id": "click-1", "dcc_type": "blender",
        "url": cdn.url("/hero.glb"), "format": "glb", "name": "Hero"
    });

    let (status, first) = post_import(&app, body.clone()).await;
    assert_eq!(status, 202, "{first}");
    let job = settle(&app, first["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok");

    // A resend (the response was lost) finds the job, even a finished one.
    let (status, again) = post_import(&app, body.clone()).await;
    assert_eq!(status, 202, "{again}");
    assert_eq!(again["job_id"], first["job_id"]);
    assert_eq!(again["request_id"], "click-1");
    assert_eq!(again["status"], "ok");
    assert_eq!(again["stage"], "completed");
    assert_eq!(cdn.downloads.load(Ordering::SeqCst), 1);
    assert_eq!(adapter.import_calls().len(), 1);

    // Another name is the same request; another URL is a conflict.
    let mut renamed = body.clone();
    renamed["name"] = json!("Other");
    assert_eq!(
        post_import(&app, renamed).await.1["job_id"],
        first["job_id"]
    );
    for (key, value) in [
        ("url", json!(cdn.url("/two-fbx.zip"))),
        ("dcc_type", json!("maya")),
        ("instance_id", json!(id)),
    ] {
        let mut changed = body.clone();
        changed[key] = value;
        let (status, error) = post_import(&app, changed).await;
        assert_eq!(status, 409, "{key}: {error}");
        assert_eq!(error["code"], "request_id_conflict");
        assert_eq!(error["retryable"], false);
    }
    // A malformed field is reported before the request ID is looked up.
    let mut short = body.clone();
    short["instance_id"] = json!("abc");
    let (status, error) = post_import(&app, short).await;
    assert_eq!(status, 400, "{error}");
    assert_eq!(error["code"], "invalid_instance_id");

    // A request refused before a job existed can be sent again as new.
    let mut refused = body.clone();
    refused["request_id"] = json!("click-2");
    refused["dcc_type"] = json!("maya");
    assert_eq!(post_import(&app, refused.clone()).await.0, 404);
    register(
        &gs,
        "maya",
        adapter.port,
        Some(declaration("maya", &["glb"], false, false)),
        OLD,
    );
    assert_eq!(post_import(&app, refused).await.0, 202);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_sends_of_one_request_id_start_one_job() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = importing_adapter(&["Hero"]).await;
    register(
        &gs,
        "blender",
        adapter.port,
        Some(declaration("blender", &["glb"], false, false)),
        OLD,
    );
    let app = routes(&service_for(&gs, &cdn, staging.path()));
    let body = json!({
        "request_id": "click-burst", "dcc_type": "blender",
        "url": cdn.url("/hero.glb"), "format": "glb"
    });
    let sends = (0..8).map(|_| {
        let app = app.clone();
        let body = body.clone();
        tokio::spawn(async move { post_import(&app, body).await })
    });
    let mut job_ids = Vec::new();
    for send in sends {
        let (status, accepted) = send.await.unwrap();
        assert_eq!(status, 202, "{accepted}");
        job_ids.push(accepted["job_id"].as_str().unwrap().to_string());
    }
    job_ids.dedup();
    assert_eq!(job_ids.len(), 1, "{job_ids:?}");
    settle(&app, &job_ids[0]).await;
    assert_eq!(adapter.import_calls().len(), 1);
    assert_eq!(cdn.downloads.load(Ordering::SeqCst), 1);
}

// ── Results ─────────────────────────────────────────────────────────────────

async fn import_once(respond: Respond, delay: Option<Duration>) -> (Value, Adapter, PathBuf) {
    import_with(respond, delay, None, "/hero.glb", "glb").await
}

/// Import `path` from the mock CDN into one declared Blender whose import
/// tool answers with `respond`; return the settled job.
async fn import_with(
    respond: Respond,
    delay: Option<Duration>,
    backend_timeout: Option<Duration>,
    path: &str,
    format: &str,
) -> (Value, Adapter, PathBuf) {
    import_through(respond, delay, backend_timeout, path, format, false).await
}

/// [`import_with`], through the gateway's call path when `indexed`.
async fn import_through(
    respond: Respond,
    delay: Option<Duration>,
    backend_timeout: Option<Duration>,
    path: &str,
    format: &str,
    indexed: bool,
) -> (Value, Adapter, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let mut gs = gateway_state(dir.path());
    if let Some(timeout) = backend_timeout {
        gs.backend_timeout = timeout;
    }
    let cdn = cdn().await;
    let adapter = adapter(respond, delay).await;
    let id = register(
        &gs,
        "blender",
        adapter.port,
        Some(declaration("blender", &[format], false, false)),
        OLD,
    );
    if indexed {
        index_import_tool(&gs, "blender", &id);
    }
    let app = routes(&service_for(&gs, &cdn, staging.path()));
    let (status, accepted) = post_import(
        &app,
        json!({"dcc_type": "blender", "url": cdn.url(path), "format": format, "name": "Hero"}),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    let root = staging.keep();
    std::mem::forget(dir);
    (job, adapter, root)
}

#[tokio::test]
async fn a_success_without_imported_nodes_is_readback_empty() {
    let (job, _, root) = import_once(Arc::new(|_, _| mcp_text(&imported(&[]), false)), None).await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "readback_empty");
    assert_eq!(job["stage"], "importing");
    assert_eq!(job["retryable"], false);
    assert!(staged_dirs(&root).is_empty(), "staging must be cleaned");
}

#[tokio::test]
async fn read_back_has_a_fixed_shape_without_paths() {
    let home = dirs::home_dir().unwrap().join("scene").join("Hero_mesh");
    let home = home.display().to_string();
    let many: Vec<String> = (0..120).map(|i| format!("Node_{i}")).collect();
    let result = json!({
        "success": true,
        "message": "Imported /Users/someone/private/Hero.glb from https://assets.meshy.ai/x",
        "context": {
            "success": true,
            "imported_nodes": [home],
            "warnings": [{
                "code": "missing_textures",
                "message": "Texture /tmp/x/a.png was not found",
                "detail": "/tmp/x/a.png"
            }],
            "extra": {"secret": "/Users/someone"}
        }
    });
    let (job, _, _) = import_once(Arc::new(move |_, _| mcp_text(&result, false)), None).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["stage"], "completed");
    assert_eq!(
        job["readback"],
        json!({
            "imported_nodes": ["Hero_mesh"],
            "imported_count": 1,
            "warnings": [{"code": "missing_textures", "message": "Texture <path> was not found"}]
        })
    );
    let message = job["message"].as_str().unwrap();
    assert!(
        !message.contains("/Users/") && !message.contains("https://"),
        "{message}"
    );
    assert!(job.get("details").is_none(), "{job}");

    // What the connector says of the animations, and nothing it does not say.
    for (extra, expected) in [
        (
            json!({"imported_animations": ["Walking"], "imported_animation_count": 1,
                   "expected_animation_count": 8, "other": "x"}),
            json!({"imported_animations": ["Walking"], "imported_animation_count": 1,
                   "expected_animation_count": 8}),
        ),
        (
            json!({"imported_animations": [], "imported_animation_count": 0}),
            json!({"imported_animations": [], "imported_animation_count": 0}),
        ),
        (
            json!({"imported_animations": "Walking", "imported_animation_count": -1,
                   "expected_animation_count": null}),
            json!({}),
        ),
    ] {
        let warnings = json!([{"code": "missing_animations", "message": "1 of 8"}]);
        let result = json!({"success": true, "context": {
            "success": true, "imported_nodes": ["Hero"], "warnings": warnings, "extra": extra
        }});
        let (job, _, _) = import_once(Arc::new(move |_, _| mcp_text(&result, false)), None).await;
        let mut readback = json!({
            "imported_nodes": ["Hero"], "imported_count": 1, "warnings": warnings
        });
        for (key, value) in expected.as_object().unwrap() {
            readback[key] = value.clone();
        }
        assert_eq!(job["readback"], readback, "{job}");
    }

    let data_result = json!({"success": true, "data": {
        "success": true, "imported_nodes": many, "warnings": []
    }});
    let (job, _, _) = import_once(Arc::new(move |_, _| mcp_text(&data_result, false)), None).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["readback"]["imported_count"], 120);
    assert_eq!(
        job["readback"]["imported_nodes"].as_array().unwrap().len(),
        100
    );
}

#[tokio::test]
async fn a_reported_failure_is_import_failed_with_the_error_message() {
    let failure = json!({
        "success": false,
        "message": "Failed to import",
        "error": "ImportError",
        "context": {
            "success": false,
            "imported_nodes": [],
            "error_message": "Import finished but added no objects from /tmp/x/Hero.glb",
            "warnings": []
        }
    });
    let (job, _, root) = import_once(Arc::new(move |_, _| mcp_text(&failure, true)), None).await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "import_failed");
    assert_eq!(job["retryable"], false);
    assert_eq!(
        job["message"],
        "Import finished but added no objects from <path>"
    );
    assert!(job.get("details").is_none(), "{job}");
    assert!(staged_dirs(&root).is_empty());
}

/// Both the indexed REST path and the MCP fallback must outlast the
/// gateway's usual two minutes. Advance time only after dispatch.
#[tokio::test]
async fn a_multi_animation_import_can_take_more_than_two_minutes() {
    for indexed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let mut gs = gateway_state(dir.path());
        gs.backend_timeout = Duration::from_secs(120);
        let cdn = cdn().await;
        let adapter = adapter(
            Arc::new(|_, _| mcp_text(&imported(&["Hero"]), false)),
            Some(Duration::from_secs(125)),
        )
        .await;
        let id = register(
            &gs,
            "blender",
            adapter.port,
            Some(declaration("blender", &["glb"], true, false)),
            OLD,
        );
        if indexed {
            index_import_tool(&gs, "blender", &id);
        }
        let redeemer = MockRedeemer::signed_in();
        redeemer.answer(
            &ticket(1),
            MockAnswer::Skinned {
                url: cdn.url("/hero.glb"),
                format: "glb".into(),
                animations: vec!["Walk".into(), "Run".into()],
            },
        );
        let app = routes(&service_for(&gs, &cdn, staging.path()).with_ticket_redeemer(redeemer));
        let (status, accepted) =
            post_import(&app, json!({"dcc_type": "blender", "ticket": ticket(1)})).await;
        assert_eq!(status, 202, "{accepted}");
        tokio::time::timeout(Duration::from_secs(5), async {
            while adapter.import_calls().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let forwarded = adapter.import_timeout_ms.lock().expect("host deadline");
        assert!(
            (125_000..=134_500).contains(&forwarded),
            "indexed={indexed}: {forwarded}"
        );
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(122)).await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::time::resume();
        let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
        assert_eq!(job["status"], "ok", "indexed={indexed}: {job}");
        assert_eq!(adapter.import_calls().len(), 1);
    }
}

#[tokio::test]
async fn an_unindexed_import_without_time_to_dispatch_never_reaches_the_host() {
    let (job, adapter, _) = import_with(
        Arc::new(|_, _| mcp_text(&imported(&["Late"]), false)),
        None,
        Some(Duration::from_millis(400)),
        "/hero.glb",
        "glb",
    )
    .await;
    assert_eq!(job["code"], "instance_offline", "{job}");
    assert!(adapter.import_calls().is_empty());
}

/// A call that reached the connector and then timed out may have imported:
/// it is not retryable, and its staged files stay an hour for the connector.
#[tokio::test]
async fn a_call_that_times_out_after_dispatch_has_an_unknown_outcome() {
    let (job, adapter, root) = import_with(
        Arc::new(|_, _| mcp_text(&imported(&["Late"]), false)),
        Some(Duration::from_secs(3)),
        Some(Duration::from_millis(800)),
        "/hero.glb",
        "glb",
    )
    .await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "outcome_unknown", "{job}");
    assert_eq!(job["stage"], "importing");
    assert_eq!(job["retryable"], false);
    assert_eq!(adapter.import_calls().len(), 1);
    assert_eq!(staged_dirs(&root).len(), 1, "kept for the connector");
}

#[tokio::test]
async fn the_gateway_policy_applies_whether_or_not_the_tool_is_indexed() {
    use meshy_dcc_gateway_core::policy::GatewayPolicy;

    let policies = [
        GatewayPolicy {
            read_only: true,
            ..GatewayPolicy::default()
        },
        GatewayPolicy {
            allowed_skill_names: vec!["blender-scene".into()],
            ..GatewayPolicy::default()
        },
    ];
    for policy in policies {
        for indexed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let staging = tempfile::tempdir().unwrap();
            let mut gs = gateway_state(dir.path());
            gs.policy = Arc::new(policy.clone());
            let cdn = cdn().await;
            let blender = importing_adapter(&["Hero"]).await;
            let id = register(
                &gs,
                "blender",
                blender.port,
                Some(declaration("blender", &["glb"], false, false)),
                OLD,
            );
            if indexed {
                index_import_tool(&gs, "blender", &id);
            }
            let app = routes(&service_for(&gs, &cdn, staging.path()));
            let (status, accepted) = post_import(
                &app,
                json!({"dcc_type": "blender", "url": cdn.url("/hero.glb"), "format": "glb"}),
            )
            .await;
            assert_eq!(status, 202, "{accepted}");
            let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
            let case = format!("indexed={indexed} {policy:?}");
            assert_eq!(job["code"], "import_failed", "{case}: {job}");
            assert_eq!(job["retryable"], false, "{case}");
            assert!(
                blender.import_calls().is_empty(),
                "{case}: the connector was called"
            );
        }
    }
}

#[tokio::test]
async fn an_indexed_call_that_breaks_after_dispatch_has_an_unknown_outcome() {
    // The connector got the call, then its answer was lost: an empty or
    // broken body, or a server error without a refusal kind.
    for answer in [
        rest_answer(200, json!("")),
        rest_answer(200, json!("{\"slug\": ")),
        rest_answer(502, json!("upstream connection reset")),
    ] {
        let respond: Respond = Arc::new(move |_, _| answer.clone());
        let (job, adapter, root) =
            import_through(respond, None, None, "/hero.glb", "glb", true).await;
        assert_eq!(job["status"], "error", "{job}");
        assert_eq!(job["code"], "outcome_unknown", "{job}");
        assert_eq!(job["stage"], "importing");
        assert_eq!(job["retryable"], false);
        assert_eq!(adapter.import_calls().len(), 1, "sent once, not replayed");
        assert_eq!(staged_dirs(&root).len(), 1, "kept for the connector");
    }
}

/// An instance whose endpoint the gateway's safety check refuses is never
/// called; the job ends as an internal error.
#[tokio::test]
async fn an_instance_the_safety_check_refuses_is_not_called() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = importing_adapter(&["Hero"]).await;
    let id = register(
        &gs,
        "blender",
        adapter.port,
        Some(declaration("blender", &["glb"], false, false)),
        OLD,
    );
    let uuid = Uuid::parse_str(&id).unwrap();
    let mut entry = gs
        .registry
        .list_all()
        .into_iter()
        .find(|entry| entry.instance_id == uuid)
        .unwrap();
    entry.metadata.insert(
        "mcp_url".into(),
        format!("http://127.0.0.1:{}/mcp?next=elsewhere", adapter.port),
    );
    gs.registry.register(entry).unwrap();
    let app = routes(&service_for(&gs, &cdn, staging.path()));

    let (status, accepted) = post_import(
        &app,
        json!({"dcc_type": "blender", "url": cdn.url("/hero.glb"), "format": "glb"}),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["code"], "internal_error", "{job}");
    assert_eq!(job["retryable"], false);
    assert!(adapter.import_calls().is_empty());
}

#[tokio::test]
async fn an_indexed_tool_the_connector_does_not_have_is_an_import_failure() {
    for kind in ["not-found", "unknown-slug"] {
        let respond: Respond = Arc::new(move |_, _| {
            rest_answer(
                404,
                json!({"kind": kind, "message": "no import tool on this connector"}),
            )
        });
        let (job, _, root) = import_through(respond, None, None, "/hero.glb", "glb", true).await;
        assert_eq!(job["status"], "error", "{kind}: {job}");
        assert_eq!(job["code"], "import_failed", "{kind}: {job}");
        assert_eq!(job["retryable"], false, "{kind}");
        assert!(
            staged_dirs(&root).is_empty(),
            "{kind}: nothing reads the files"
        );
    }
}

// ── Archives ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn usdz_and_3mf_are_imported_as_files_not_unpacked() {
    for (path, format) in [("/model.usdz", "usdz"), ("/print.3mf", "3mf")] {
        let seen = Arc::new(Mutex::new(Value::Null));
        let record = seen.clone();
        let respond: Respond = Arc::new(move |_, args| {
            *record.lock() = args.clone();
            mcp_text(&imported(&["Model"]), false)
        });
        let (job, _, _) = import_with(respond, None, None, path, format).await;
        assert_eq!(job["status"], "ok", "{format}: {job}");
        let args = seen.lock().clone();
        let local = args["descriptor"]["variants"][0]["local_path"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(local.ends_with(&format!(".{format}")), "{format}: {args}");
        assert_eq!(args["descriptor"]["variants"][0]["format"], format);
    }
}

#[tokio::test]
async fn an_archive_without_exactly_one_model_of_the_format_is_a_mismatch() {
    for path in ["/two-fbx.zip", "/glb-only.zip"] {
        let (job, adapter, root) = import_with(
            Arc::new(|_, _| mcp_text(&imported(&["X"]), false)),
            None,
            None,
            path,
            "fbx",
        )
        .await;
        assert_eq!(job["status"], "error", "{path}: {job}");
        assert_eq!(job["code"], "asset_format_mismatch", "{path}: {job}");
        assert_eq!(job["stage"], "downloading");
        assert_eq!(job["retryable"], false);
        assert!(adapter.import_calls().is_empty());
        assert!(staged_dirs(&root).is_empty());
    }
}

// ── Conflicts: needs_action, resolve, cancel, expiry ────────────────────────

/// A connector that reports an open project until it is told what to do.
fn project_host(code: &'static str, dirty: bool) -> Respond {
    Arc::new(move |_, args| {
        if args["extra"]["conflict_policy"] == "ask" {
            mcp_text(
                &json!({
                    "success": false,
                    "message": "A project is open",
                    "context": {
                        "success": false,
                        "imported_nodes": [],
                        "error_message": "A project is open",
                        "extra": {"needs_action": {
                            "code": code,
                            "message": "A project is open",
                            "details": {
                                "dirty": dirty,
                                "file_name": "/Users/someone/work/orb.spp",
                                "allowed_policies": ["close_and_new", "import_resource"],
                                "project_path": "/Users/someone/work/orb.spp"
                            }
                        }}
                    }
                }),
                false,
            )
        } else {
            mcp_text(&imported(&["Hero_texture_set"]), false)
        }
    })
}

struct Conflict {
    app: Router,
    job_id: String,
    adapter: Adapter,
    staging: tempfile::TempDir,
    _dir: tempfile::TempDir,
    _cdn: Cdn,
    service: ImportService,
}

async fn conflict(code: &'static str, dirty: bool) -> Conflict {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = adapter(project_host(code, dirty), None).await;
    register(
        &gs,
        "substance3d_painter",
        adapter.port,
        Some(declaration("painter", &["glb"], false, true)),
        OLD,
    );
    let service = service_for(&gs, &cdn, staging.path());
    let app = routes(&service);
    let (status, accepted) = post_import(
        &app,
        json!({"dcc_type": "substance3d_painter", "url": cdn.url("/hero.glb"), "format": "glb"}),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job_id = accepted["job_id"].as_str().unwrap().to_string();
    let job = settle(&app, &job_id).await;
    assert_eq!(job["status"], "needs_action", "{job}");
    Conflict {
        app,
        job_id,
        adapter,
        staging,
        _dir: dir,
        _cdn: cdn,
        service,
    }
}

#[tokio::test]
async fn needs_action_details_are_limited_to_the_documented_keys() {
    let c = conflict("project_already_open", true).await;
    let (_, job) = get_job(&c.app, &c.job_id).await;
    assert_eq!(job["code"], "project_already_open");
    assert_eq!(job["stage"], "awaiting_resolution");
    assert_eq!(
        job["details"],
        json!({"dirty": true, "file_name": "orb.spp", "allowed_policies": ["import_resource"]}),
        "a dirty project never offers close_and_new"
    );
    assert_eq!(staged_dirs(c.staging.path()).len(), 1, "kept for resolve");

    let (status, error) = resolve(
        &c.app,
        &c.job_id,
        json!({"conflict_policy": "close_and_new"}),
    )
    .await;
    assert_eq!(status, 409, "{error}");
    assert_eq!(error["code"], "policy_not_allowed");

    let (status, accepted) = resolve(
        &c.app,
        &c.job_id,
        json!({"conflict_policy": "import_resource"}),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job = settle(&c.app, &c.job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(c.adapter.import_calls().len(), 2);
    assert!(
        staged_dirs(c.staging.path()).is_empty(),
        "cleaned after the import"
    );
}

#[tokio::test]
async fn needs_action_from_a_target_without_project_options_is_a_failure() {
    let respond = project_host("project_already_open", false);
    let (job, _, _) = import_with(
        Arc::new(move |tool, args| {
            let mut args = args.clone();
            args["extra"]["conflict_policy"] = json!("ask");
            respond(tool, &args)
        }),
        None,
        None,
        "/hero.glb",
        "glb",
    )
    .await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "import_failed", "{job}");
    assert_eq!(job["message"], "A project is open", "{job}");
    assert!(job.get("details").is_none(), "{job}");
}

#[tokio::test]
async fn cancel_ends_any_needs_action_and_removes_its_files() {
    for code in ["project_already_open", "license_prompt"] {
        let c = conflict(code, false).await;
        let (status, job) = resolve(&c.app, &c.job_id, json!({"conflict_policy": "cancel"})).await;
        assert_eq!(status, 200, "{code}: {job}");
        assert_eq!(job["job_id"], c.job_id.as_str());
        assert_eq!(job["status"], "error");
        assert_eq!(job["code"], "cancelled");
        assert_eq!(job["stage"], "awaiting_resolution");
        assert_eq!(job["retryable"], true);
        assert!(staged_dirs(c.staging.path()).is_empty(), "{code}");
        assert!(!c.service.is_busy());
        assert_eq!(c.adapter.import_calls().len(), 1, "cancel does not import");

        let (status, error) =
            resolve(&c.app, &c.job_id, json!({"conflict_policy": "cancel"})).await;
        assert_eq!(status, 409, "{error}");
        assert_eq!(error["code"], "job_not_awaiting_action");
    }
}

#[tokio::test]
async fn cancel_works_after_the_staged_files_are_gone() {
    let c = conflict("project_already_open", false).await;
    for dir in staged_dirs(c.staging.path()) {
        std::fs::remove_dir_all(dir).unwrap();
    }
    let (status, error) = resolve(
        &c.app,
        &c.job_id,
        json!({"conflict_policy": "import_resource"}),
    )
    .await;
    assert_eq!(status, 409, "{error}");
    assert_eq!(error["code"], "staged_asset_unavailable");
    assert_eq!(error["retryable"], true);
    let (status, job) = resolve(&c.app, &c.job_id, json!({"conflict_policy": "cancel"})).await;
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["code"], "cancelled");
}

#[tokio::test]
async fn needs_action_expires_after_ten_minutes() {
    let c = conflict("project_already_open", false).await;
    assert!(c.service.is_busy());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(9 * 60)).await;
    let (_, job) = get_job(&c.app, &c.job_id).await;
    assert_eq!(job["status"], "needs_action", "{job}");
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let (_, job) = get_job(&c.app, &c.job_id).await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "action_expired");
    assert_eq!(job["stage"], "awaiting_resolution");
    assert_eq!(job["retryable"], true);
    assert!(!c.service.is_busy());
    assert!(staged_dirs(c.staging.path()).is_empty());
    let (status, error) = resolve(
        &c.app,
        &c.job_id,
        json!({"conflict_policy": "import_resource"}),
    )
    .await;
    assert_eq!(
        (status, error["code"].clone()),
        (409, json!("job_not_awaiting_action"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_resolves_import_once() {
    for round in 0..6 {
        let c = conflict("project_already_open", false).await;
        let barrier = Arc::new(tokio::sync::Barrier::new(12));
        let tasks: Vec<_> = (0..12)
            .map(|_| {
                let app = c.app.clone();
                let job_id = c.job_id.clone();
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait().await;
                    resolve(&app, &job_id, json!({"conflict_policy": "import_resource"})).await
                })
            })
            .collect();
        let mut accepted = 0;
        for task in tasks {
            let (status, body) = task.await.unwrap();
            match status {
                202 => accepted += 1,
                409 => assert_eq!(body["code"], "job_not_awaiting_action", "{body}"),
                other => panic!("round {round}: {other} {body}"),
            }
        }
        assert_eq!(accepted, 1, "round {round}");
        settle(&c.app, &c.job_id).await;
        assert_eq!(c.adapter.import_calls().len(), 2, "round {round}");
    }
}

// ── A link's confirmation card stays interactive ────────────────────────────

/// Queue a link import of `ticket(7)` to Substance 3D Painter, carrying the
/// parameters earlier links did (a format, `close_and_new`, an instance and
/// animation), confirm it with the card's defaults, submit the import the
/// confirmation hands back and wait for it to stop for a decision.
#[cfg(feature = "admin")]
async fn confirmed_link_conflict(dirty: bool) -> (Conflict, Arc<MockRedeemer>) {
    use axum::extract::{Path as Id, State};

    use crate::gateway::admin::application::cloud::{
        EnqueuePendingImportBody, handle_pending_imports_confirm,
    };
    use crate::gateway::admin::state::AdminState;

    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = adapter(project_host("project_already_open", dirty), None).await;
    register(
        &gs,
        "substance3d_painter",
        adapter.port,
        Some(declaration("painter", &["glb"], false, true)),
        OLD,
    );
    let redeemer = MockRedeemer::signed_in();
    redeemer.answer(&ticket(7), MockAnswer::Url(cdn.url("/hero.glb")));
    let service = service_for(&gs, &cdn, staging.path()).with_ticket_redeemer(redeemer.clone());
    let admin = AdminState::new(gs).with_imports(service.clone());

    let link: EnqueuePendingImportBody = serde_json::from_value(json!({
        "request_id": "link-7",
        "dcc_type": "substance3d_painter",
        "ticket": ticket(7),
        "region": "global",
        "format": "fbx",
        "conflict_policy": "close_and_new",
        "instance_id": Uuid::new_v4().to_string(),
        "animation": true
    }))
    .unwrap();
    let item = admin
        .pending_imports
        .enqueue(link, admin.imports())
        .unwrap();
    let response = handle_pending_imports_confirm(State(admin.clone()), Id(item.id), None).await;
    assert_eq!(response.status(), 200);
    let confirmed: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    let request = confirmed["import_request"].clone();
    assert_eq!(request["conflict_policy"], "ask", "{confirmed}");

    let app = routes(&service);
    let (status, accepted) = post_import(&app, request).await;
    assert_eq!(status, 202, "{accepted}");
    let job_id = accepted["job_id"].as_str().unwrap().to_string();
    let job = settle(&app, &job_id).await;
    assert_eq!(job["status"], "needs_action", "{job}");
    assert_eq!(job["code"], "project_already_open", "{job}");
    assert_eq!(job["stage"], "awaiting_resolution", "{job}");
    // Meshy picked the format from the connector's, not the link's.
    assert_eq!(redeemer.formats_sent(), vec![vec!["glb".to_string()]]);
    let calls = adapter.import_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["extra"]["conflict_policy"], "ask");
    assert_eq!(
        calls[0]["descriptor"]["variants"][0]["format"], "glb",
        "{}",
        calls[0]
    );
    (
        Conflict {
            app,
            job_id,
            adapter,
            staging,
            _dir: dir,
            _cdn: cdn,
            service,
        },
        redeemer,
    )
}

/// An import a link's confirmation card starts is interactive, whatever the
/// link carried: it stops at `needs_action` for an open project, `resolve`
/// decides it with the staged file (no second redeem or download), and a
/// project with unsaved changes is never offered `close_and_new`.
#[cfg(feature = "admin")]
#[tokio::test]
async fn a_confirmed_link_asks_before_replacing_an_open_project() {
    let (c, redeemer) = confirmed_link_conflict(false).await;
    let (_, job) = get_job(&c.app, &c.job_id).await;
    assert_eq!(
        job["details"]["allowed_policies"],
        json!(["close_and_new", "import_resource"]),
        "{job}"
    );
    let (status, accepted) = resolve(
        &c.app,
        &c.job_id,
        json!({"conflict_policy": "close_and_new"}),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job = settle(&c.app, &c.job_id).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["format"], "glb", "{job}");
    let calls = c.adapter.import_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["extra"]["conflict_policy"], "close_and_new");
    assert_eq!(redeemer.redeems().len(), 1, "resolve redeems nothing");
    assert!(staged_dirs(c.staging.path()).is_empty());

    let (c, _) = confirmed_link_conflict(true).await;
    let (_, job) = get_job(&c.app, &c.job_id).await;
    assert_eq!(
        job["details"],
        json!({"dirty": true, "file_name": "orb.spp", "allowed_policies": ["import_resource"]}),
        "unsaved changes are never offered close_and_new"
    );
    let (status, error) = resolve(
        &c.app,
        &c.job_id,
        json!({"conflict_policy": "close_and_new"}),
    )
    .await;
    assert_eq!(status, 409, "{error}");
    assert_eq!(error["code"], "policy_not_allowed");
    let (status, accepted) = resolve(
        &c.app,
        &c.job_id,
        json!({"conflict_policy": "import_resource"}),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(settle(&c.app, &c.job_id).await["status"], "ok");
}

/// A decision a link's import waits for expires after ten minutes.
#[cfg(feature = "admin")]
#[tokio::test]
async fn a_confirmed_links_decision_expires_after_ten_minutes() {
    let (c, _) = confirmed_link_conflict(false).await;
    assert!(c.service.is_busy());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(9 * 60)).await;
    let (_, job) = get_job(&c.app, &c.job_id).await;
    assert_eq!(job["status"], "needs_action", "{job}");
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let (_, job) = get_job(&c.app, &c.job_id).await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "action_expired");
    assert_eq!(job["retryable"], true);
    assert!(!c.service.is_busy());
    assert!(staged_dirs(c.staging.path()).is_empty());
    let (status, error) = resolve(
        &c.app,
        &c.job_id,
        json!({"conflict_policy": "import_resource"}),
    )
    .await;
    assert_eq!(
        (status, error["code"].clone()),
        (409, json!("job_not_awaiting_action"))
    );
}

// ── Staging cleanup ─────────────────────────────────────────────────────────

#[tokio::test]
async fn staged_files_are_removed_when_a_job_ends() {
    let (job, _, root) =
        import_once(Arc::new(|_, _| mcp_text(&imported(&["Hero"]), false)), None).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert!(staged_dirs(&root).is_empty());
}

#[tokio::test]
async fn orphaned_staging_directories_are_removed_at_start_and_every_hour() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let root = staging.path();
    let make = |name: &str, age: Duration, ours: bool| {
        let path = root.join(name);
        std::fs::create_dir_all(path.join("extracted")).unwrap();
        std::fs::write(path.join("extracted").join("a.glb"), b"x").unwrap();
        if ours {
            let marker = path.join(meshy_dcc_cloud::asset::STAGING_MARKER);
            std::fs::write(&marker, b"").unwrap();
            set_mtime(&marker, age);
        }
        set_mtime(&path, age);
        path
    };
    let old = make("req-old-1", Duration::from_secs(2 * 3600), true);
    let young = make("req-young-1", Duration::from_secs(20 * 60), true);
    let earlier_release = make("req-earlier-1", Duration::from_secs(48 * 3600), false);

    let _service = service_for(&gs, &cdn, root);
    for _ in 0..50 {
        if !old.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !old.exists(),
        "an orphan over an hour old is removed at start"
    );
    assert!(young.exists(), "a directory under an hour old is kept");
    assert!(
        earlier_release.exists(),
        "a directory an earlier release left is kept"
    );

    let later = make("req-old-2", Duration::from_secs(3 * 3600), true);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(3601)).await;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!later.exists(), "the hourly sweep removes orphans");
    assert!(young.exists());
    assert!(earlier_release.exists());
}

#[tokio::test]
async fn outcome_unknown_files_are_removed_an_hour_after_the_job_ends() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let mut gs = gateway_state(dir.path());
    gs.backend_timeout = Duration::from_millis(800);
    let cdn = cdn().await;
    let adapter = adapter(
        Arc::new(|_, _| mcp_text(&imported(&["Late"]), false)),
        Some(Duration::from_secs(3)),
    )
    .await;
    register(
        &gs,
        "blender",
        adapter.port,
        Some(declaration("blender", &["glb"], false, false)),
        OLD,
    );
    let service = service_for(&gs, &cdn, staging.path());
    let app = routes(&service);
    let (_, accepted) = post_import(
        &app,
        json!({"dcc_type": "blender", "url": cdn.url("/hero.glb"), "format": "glb"}),
    )
    .await;
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["code"], "outcome_unknown", "{job}");
    assert_eq!(staged_dirs(staging.path()).len(), 1);

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(30 * 60)).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(staged_dirs(staging.path()).len(), 1, "kept within the hour");
    tokio::time::advance(Duration::from_secs(31 * 60)).await;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        staged_dirs(staging.path()).is_empty(),
        "removed after the hour"
    );
}

// ── Response time ───────────────────────────────────────────────────────────

/// A starting instance that does not answer its readiness probe does not
/// hold `/targets` past the probe budget.
#[tokio::test]
async fn targets_answer_within_the_probe_budget() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let (port, _stop) = spawn(
        Router::new()
            .route(
                "/v1/readyz",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    "late"
                }),
            )
            .route(
                "/health",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    "late"
                }),
            )
            .route(
                "/healthz",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    "late"
                }),
            ),
    )
    .await;
    let mut entry = ServiceEntry::new("blender", "127.0.0.1", port);
    entry.status = ServiceStatus::Booting;
    gs.registry.register(entry).unwrap();
    let app = routes(&service_for(&gs, &cdn, staging.path()));

    let started = Instant::now();
    let (status, _) = send(&app, Method::GET, &format!("{PREFIX}/targets"), None).await;
    let took = started.elapsed();
    assert_eq!(status, 200);
    assert!(took < Duration::from_millis(2_700), "took {took:?}");
}

// ── Auto-launch ─────────────────────────────────────────────────────────────

/// An [`ImportHost`] with the connector of `dcc` installed, whose launch
/// takes [`START_TIME`] and starts `launched` (it registers `register_after`
/// later).
struct LaunchHost {
    dcc: &'static str,
    gateway: GatewayImportHost,
    gs: GatewayState,
    launched: Mutex<Option<(String, u16, Option<Value>)>>,
    register_after: Mutex<Duration>,
    launches: AtomicUsize,
    report_id: bool,
    /// An instance that gets ready right after the starting ones were read.
    ready_next: Mutex<Option<ServiceEntry>>,
}

#[async_trait::async_trait]
impl ImportHost for LaunchHost {
    async fn live_instances(&self) -> Vec<ServiceEntry> {
        self.gateway.live_instances().await
    }
    async fn booting_instances(&self) -> Vec<ServiceEntry> {
        let booting = self.gateway.booting_instances().await;
        if let Some(entry) = self.ready_next.lock().take() {
            self.gs.registry.register(entry).unwrap();
        }
        booting
    }
    fn instance_status(&self, entry: &ServiceEntry) -> String {
        self.gateway.instance_status(entry)
    }
    fn is_safe_target(&self, entry: &ServiceEntry) -> bool {
        self.gateway.is_safe_target(entry)
    }
    fn indexed_tools(&self, instance_id: Uuid) -> Vec<IndexedTool> {
        self.gateway.indexed_tools(instance_id)
    }
    fn installed_hosts(&self) -> Vec<InstalledDccInfo> {
        vec![InstalledDccInfo {
            dcc_type: self.dcc.into(),
            display_name: self.dcc.into(),
            adapter_version: Some("0.2.0".into()),
            per_project: false,
            can_auto_launch: true,
            installed: true,
            ..InstalledDccInfo::default()
        }]
    }
    async fn launch_host(&self, dcc_type: &str) -> Result<Option<String>, HostError> {
        assert_eq!(dcc_key(dcc_type), dcc_key(self.dcc));
        self.launches.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(START_TIME).await;
        let Some((id, port, declaration)) = self.launched.lock().clone() else {
            return Err(HostError::new("launch_failed", "no launch plan", false));
        };
        let gs = self.gs.clone();
        let after = *self.register_after.lock();
        let register_id = id.clone();
        let dcc = self.dcc;
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let mut entry = ServiceEntry::new(dcc, "127.0.0.1", port);
            entry.instance_id = Uuid::parse_str(&register_id).unwrap();
            entry
                .metadata
                .insert("mcp_url".into(), format!("http://127.0.0.1:{port}/mcp"));
            if let Some(declaration) = declaration {
                entry
                    .extras
                    .insert("capabilities".into(), json!({"scene_import": declaration}));
            }
            gs.registry.register(entry).unwrap();
        });
        Ok(self.report_id.then_some(id))
    }
    async fn load_skill(
        &self,
        instance_id: &str,
        dcc_type: &str,
        skill: &str,
    ) -> Result<(), String> {
        self.gateway.load_skill(instance_id, dcc_type, skill).await
    }
    async fn call_tool(
        &self,
        entry: &ServiceEntry,
        skill: &str,
        tool: &str,
        arguments: Value,
        request_id: &str,
        budget: Duration,
    ) -> Result<Value, HostError> {
        self.gateway
            .call_tool(entry, skill, tool, arguments, request_id, budget)
            .await
    }
}

/// How long the mock's standard start takes.
const START_TIME: Duration = Duration::from_millis(200);

struct Launch {
    app: Router,
    service: ImportService,
    other: Adapter,
    fresh: Adapter,
    host: Arc<LaunchHost>,
    fresh_id: String,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
    _cdn: Cdn,
}

async fn launch_setup(declaration: Option<Value>, report_id: bool) -> Launch {
    launch_setup_for("blender", declaration, report_id).await
}

async fn launch_setup_for(
    dcc: &'static str,
    declaration: Option<Value>,
    report_id: bool,
) -> Launch {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let other = importing_adapter(&["Wrong"]).await;
    let fresh = importing_adapter(&["Right"]).await;
    let fresh_id = Uuid::new_v4().to_string();
    let host = Arc::new(LaunchHost {
        dcc,
        gateway: GatewayImportHost::new(gs.clone()),
        gs: gs.clone(),
        launched: Mutex::new(Some((fresh_id.clone(), fresh.port, declaration))),
        register_after: Mutex::new(Duration::from_millis(600)),
        launches: AtomicUsize::new(0),
        report_id,
        ready_next: Mutex::default(),
    });
    let service = ImportService::new(host.clone(), fetcher(&cdn, staging.path()));
    let app = routes(&service);
    Launch {
        app,
        service,
        other,
        fresh,
        host,
        fresh_id,
        _dirs: (dir, staging),
        _cdn: cdn,
    }
}

impl Launch {
    async fn send(&self, format: &str) -> Value {
        let (status, accepted) = post_import(
            &self.app,
            json!({
                "dcc_type": "blender", "url": self._cdn.url("/hero.glb"),
                "format": format, "auto_launch_confirmed": true
            }),
        )
        .await;
        assert_eq!(status, 202, "{accepted}");
        assert_eq!(accepted["stage"], "launching_host");
        settle(&self.app, accepted["job_id"].as_str().unwrap()).await
    }

    /// Another Blender of the user's that comes up while the launch runs.
    fn other_appears(&self) {
        let gs = self.host.gs.clone();
        let port = self.other.port;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            register(
                &gs,
                "blender",
                port,
                Some(declaration("blender", &["glb"], false, false)),
                OLD,
            );
        });
    }
}

#[tokio::test]
async fn auto_launch_imports_only_into_the_instance_it_started() {
    let l = launch_setup(Some(declaration("blender", &["glb"], false, false)), true).await;
    l.other_appears();
    let job = l.send("glb").await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["instance_id"], l.fresh_id.as_str());
    assert_eq!(l.fresh.import_calls().len(), 1);
    assert!(
        l.other.import_calls().is_empty(),
        "another Blender was used"
    );
}

#[tokio::test]
async fn auto_launch_that_cannot_name_its_instance_fails_instead_of_guessing() {
    let l = launch_setup(Some(declaration("blender", &["glb"], false, false)), false).await;
    l.other_appears();
    let job = l.send("glb").await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "launch_failed", "{job}");
    assert_eq!(job["retryable"], false);
    assert!(l.other.import_calls().is_empty());
}

#[tokio::test]
async fn auto_launch_checks_the_new_instance_against_its_declaration() {
    let l = launch_setup(
        Some(declaration("blender", &["fbx", "obj"], false, false)),
        true,
    )
    .await;
    let job = l.send("glb").await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "unsupported_format", "{job}");
    assert_eq!(job["stage"], "launching_host");
    assert_eq!(job["supported_formats"], json!(["fbx", "obj"]));
    assert_eq!(job["instance_id"], l.fresh_id.as_str());
    assert_eq!(job["retryable"], true);
    assert!(l.fresh.import_calls().is_empty());
}

#[tokio::test]
async fn a_launch_failure_is_not_retryable() {
    let l = launch_setup(None, true).await;
    *l.host.launched.lock() = None;
    let job = l.send("glb").await;
    assert_eq!(job["code"], "launch_failed", "{job}");
    assert_eq!(job["stage"], "launching_host");
    assert_eq!(job["retryable"], false);
}

#[tokio::test(start_paused = true)]
async fn a_started_host_that_never_connects_times_out_without_retry() {
    let l = launch_setup(Some(declaration("blender", &["glb"], false, false)), true).await;
    *l.host.register_after.lock() = Duration::from_secs(3600);
    let (status, accepted) = post_import(
        &l.app,
        json!({
            "dcc_type": "blender", "url": l._cdn.url("/hero.glb"),
            "format": "glb", "auto_launch_confirmed": true
        }),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let job_id = accepted["job_id"].as_str().unwrap();
    let started = tokio::time::Instant::now();
    let mut job = Value::Null;
    for _ in 0..400 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        job = get_job(&l.app, job_id).await.1;
        if job["status"] != "running" {
            break;
        }
    }
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "launch_timeout", "{job}");
    assert_eq!(job["stage"], "launching_host");
    assert_eq!(job["retryable"], false, "the host may still be starting");
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(90) && waited <= Duration::from_secs(185),
        "{waited:?}"
    );
    assert!(l.fresh.import_calls().is_empty());
}

/// Cancelling a job that is starting its host ends the job at once. The
/// host goes on starting and nothing is imported for the cancelled job; a
/// job sent meanwhile joins that start instead of starting the host again.
#[tokio::test]
async fn cancelling_a_job_that_starts_its_host_leaves_the_host_starting() {
    let l = launch_setup(Some(declaration("blender", &["glb"], false, false)), true).await;
    let body = |request_id: &str| {
        json!({
            "request_id": request_id, "dcc_type": "blender", "url": l._cdn.url("/hero.glb"),
            "format": "glb", "auto_launch_confirmed": true
        })
    };
    let (status, accepted) = post_import(&l.app, body("launch-cancelled")).await;
    assert_eq!(status, 202, "{accepted}");
    let cancelled_id = accepted["job_id"].as_str().unwrap().to_string();
    // Cancel once the start is under way.
    while l.host.launches.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let job = l.service.cancel(&cancelled_id).unwrap();
    assert_eq!(job.code.as_deref(), Some("cancelled"));
    assert_eq!(job.stage, "launching_host");
    assert_eq!(job.retryable, Some(true));

    let (status, accepted) = post_import(&l.app, body("launch-kept")).await;
    assert_eq!(status, 202, "{accepted}");
    let job = settle(&l.app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["instance_id"], l.fresh_id.as_str());
    assert_eq!(
        l.host.launches.load(Ordering::SeqCst),
        1,
        "the host was started again"
    );
    assert_eq!(
        l.fresh.import_calls().len(),
        1,
        "the cancelled job imported"
    );
    let (_, job) = get_job(&l.app, &cancelled_id).await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "cancelled", "{job}");
}

/// Whether job `job_id` of `service` still holds its ticket.
fn holds_ticket(service: &ImportService, job_id: &str) -> bool {
    let job = service.jobs().get(job_id).expect("job");
    match &job.request.source {
        AssetSource::Ticket(ticket) => ticket.peek().is_some(),
        AssetSource::Url { .. } => false,
    }
}

/// A ticket job cancelled while it starts its host drops its ticket, and
/// the instance that comes up is neither redeemed for nor imported into.
#[tokio::test]
async fn a_ticket_job_cancelled_while_its_host_starts_redeems_nothing() {
    let mut l = launch_setup(Some(declaration("blender", &["glb"], false, false)), true).await;
    let redeemer = MockRedeemer::signed_in();
    redeemer.answer(&ticket(1), MockAnswer::Url(l._cdn.url("/hero.glb")));
    l.service = ImportService::new(l.host.clone(), fetcher(&l._cdn, l._dirs.1.path()))
        .with_ticket_redeemer(redeemer.clone());
    l.app = routes(&l.service);
    let (status, accepted) = post_import(
        &l.app,
        json!({"dcc_type": "blender", "ticket": ticket(1), "auto_launch_confirmed": true}),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["stage"], "launching_host");
    let job_id = accepted["job_id"].as_str().unwrap().to_string();
    while l.host.launches.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let job = l.service.cancel(&job_id).unwrap();
    assert_eq!(job.code.as_deref(), Some("cancelled"));
    assert_eq!(job.stage, "launching_host");
    assert!(!holds_ticket(&l.service, &job_id));

    // The host comes up and declares after 600 ms.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        l.host
            .gateway
            .live_instances()
            .await
            .iter()
            .any(|entry| entry.instance_id.to_string() == l.fresh_id),
        "the host stopped starting"
    );
    assert!(redeemer.redeems().is_empty(), "the ticket was redeemed");
    assert!(l.fresh.import_calls().is_empty());
}

/// Likewise while it waits for a starting instance to declare: once the
/// instance declares, nothing is redeemed or imported.
#[tokio::test]
async fn a_ticket_job_cancelled_while_its_target_declares_redeems_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = importing_adapter(&["Hero"]).await;
    let id = register(&gs, "blender", adapter.port, None, Duration::ZERO);
    let redeemer = MockRedeemer::signed_in();
    redeemer.answer(&ticket(2), MockAnswer::Url(cdn.url("/hero.glb")));
    let service = service_for(&gs, &cdn, staging.path()).with_ticket_redeemer(redeemer.clone());
    let app = routes(&service);
    let (status, accepted) =
        post_import(&app, json!({"dcc_type": "blender", "ticket": ticket(2)})).await;
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["stage"], "launching_host");
    let job_id = accepted["job_id"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let job = service.cancel(&job_id).unwrap();
    assert_eq!(job.code.as_deref(), Some("cancelled"));
    assert_eq!(job.stage, "launching_host");
    assert!(!holds_ticket(&service, &job_id));

    declare(&gs, &id, declaration("blender", &["glb"], false, false));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(redeemer.redeems().is_empty(), "the ticket was redeemed");
    assert!(adapter.import_calls().is_empty());
    assert_eq!(cdn.downloads.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_auto_launches_of_one_host_start_it_once() {
    let l = launch_setup(Some(declaration("blender", &["glb"], false, false)), true).await;
    let jobs: Vec<_> = (0..3)
        .map(|i| {
            let app = l.app.clone();
            let url = l._cdn.url("/hero.glb");
            tokio::spawn(async move {
                let (status, accepted) = post_import(
                    &app,
                    json!({
                        "request_id": format!("launch-{i}"), "dcc_type": "blender",
                        "url": url, "format": "glb", "auto_launch_confirmed": true
                    }),
                )
                .await;
                assert_eq!(status, 202, "{accepted}");
                settle(&app, accepted["job_id"].as_str().unwrap()).await
            })
        })
        .collect();
    for job in jobs {
        let job = job.await.unwrap();
        assert_eq!(job["status"], "ok", "{job}");
        assert_eq!(job["instance_id"], l.fresh_id.as_str());
    }
    assert_eq!(l.host.launches.load(Ordering::SeqCst), 1);
}

/// Jobs that spell one host's type differently share its start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_launches_that_spell_one_host_differently_start_it_once() {
    let painter = "substance3d_painter";
    let l = launch_setup_for(
        painter,
        Some(declaration(painter, &["glb"], false, false)),
        true,
    )
    .await;
    let jobs: Vec<_> = [
        "substance3d_painter",
        "substance3d-painter",
        "Substance3D-Painter",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, spelling)| {
        let app = l.app.clone();
        let url = l._cdn.url("/hero.glb");
        tokio::spawn(async move {
            let (status, accepted) = post_import(
                &app,
                json!({
                    "request_id": format!("launch-{i}"), "dcc_type": spelling,
                    "url": url, "format": "glb", "auto_launch_confirmed": true
                }),
            )
            .await;
            assert_eq!(status, 202, "{spelling}: {accepted}");
            settle(&app, accepted["job_id"].as_str().unwrap()).await
        })
    })
    .collect();
    for job in jobs {
        let job = job.await.unwrap();
        assert_eq!(job["status"], "ok", "{job}");
        assert_eq!(job["instance_id"], l.fresh_id.as_str());
    }
    assert_eq!(l.host.launches.load(Ordering::SeqCst), 1);
}

/// An [`ImportHost`] that starts hosts as the gateway does, through the
/// launch plan in its registry, with the connector of `installed` installed.
#[cfg(unix)]
struct PlanLaunchHost {
    gateway: GatewayImportHost,
    installed: &'static str,
}

#[cfg(unix)]
#[async_trait::async_trait]
impl ImportHost for PlanLaunchHost {
    async fn live_instances(&self) -> Vec<ServiceEntry> {
        self.gateway.live_instances().await
    }
    fn instance_status(&self, entry: &ServiceEntry) -> String {
        self.gateway.instance_status(entry)
    }
    fn is_safe_target(&self, entry: &ServiceEntry) -> bool {
        self.gateway.is_safe_target(entry)
    }
    fn indexed_tools(&self, instance_id: Uuid) -> Vec<IndexedTool> {
        self.gateway.indexed_tools(instance_id)
    }
    fn installed_hosts(&self) -> Vec<InstalledDccInfo> {
        vec![InstalledDccInfo {
            dcc_type: self.installed.into(),
            display_name: self.installed.into(),
            adapter_version: Some("0.2.0".into()),
            per_project: false,
            can_auto_launch: true,
            installed: true,
            ..InstalledDccInfo::default()
        }]
    }
    async fn launch_host(&self, dcc_type: &str) -> Result<Option<String>, HostError> {
        self.gateway.launch_host(dcc_type).await
    }
    async fn load_skill(
        &self,
        instance_id: &str,
        dcc_type: &str,
        skill: &str,
    ) -> Result<(), String> {
        self.gateway.load_skill(instance_id, dcc_type, skill).await
    }
    async fn call_tool(
        &self,
        entry: &ServiceEntry,
        skill: &str,
        tool: &str,
        arguments: Value,
        request_id: &str,
        budget: Duration,
    ) -> Result<Value, HostError> {
        self.gateway
            .call_tool(entry, skill, tool, arguments, request_id, budget)
            .await
    }
}

/// Install records Painter's launch plan under the catalog's spelling
/// `substance3d_painter`. A confirmed import that spells it
/// `substance3d-painter` starts Painter through that plan and imports into
/// the instance the start created.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_launch_starts_the_installed_host_however_the_request_spells_it() {
    use meshy_dcc_lifecycle::domain::start_instance::LAUNCH_PLAN_DIR_NAME;

    let painter = "substance3d_painter";
    let dir = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let cdn = cdn().await;
    let adapter = importing_adapter(&["Hero"]).await;

    // The host writes its start's operation ID, as a connector stamps it
    // into its registry row.
    let marker = dir.path().join("started.txt");
    let script = format!(
        "echo \"$MESHY_DCC_START_OPERATION_ID\" > '{0}.tmp'; mv '{0}.tmp' '{0}'",
        marker.display()
    );
    let plans = gs.registry.registry_dir().join(LAUNCH_PLAN_DIR_NAME);
    std::fs::create_dir_all(&plans).unwrap();
    std::fs::write(
        plans.join(format!("{painter}.json")),
        json!({
            "schema_version": 1,
            "dcc_type": painter,
            "executable": "/bin/sh",
            "argv": ["{executable}", "-c", script],
        })
        .to_string(),
    )
    .unwrap();
    let registering = {
        let gs = gs.clone();
        let port = adapter.port;
        tokio::spawn(async move {
            for _ in 0..250 {
                if let Ok(text) = std::fs::read_to_string(&marker)
                    && let Some(operation) = text.lines().next().filter(|line| !line.is_empty())
                {
                    let mut entry = ServiceEntry::new(painter, "127.0.0.1", port);
                    entry
                        .metadata
                        .insert("mcp_url".into(), format!("http://127.0.0.1:{port}/mcp"));
                    entry
                        .metadata
                        .insert("meshy_dcc_operation_id".into(), operation.into());
                    entry.extras.insert(
                        "capabilities".into(),
                        json!({"scene_import": declaration(painter, &["glb"], false, false)}),
                    );
                    let id = entry.instance_id.to_string();
                    gs.registry.register(entry).unwrap();
                    return Some(id);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            None
        })
    };
    let host = Arc::new(PlanLaunchHost {
        gateway: GatewayImportHost::new(gs.clone()),
        installed: painter,
    });
    let app = routes(&ImportService::new(host, fetcher(&cdn, staging.path())));

    let (status, accepted) = post_import(
        &app,
        json!({
            "dcc_type": "substance3d-painter", "url": cdn.url("/hero.glb"),
            "format": "glb", "auto_launch_confirmed": true
        }),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["stage"], "launching_host");
    let job = settle(&app, accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["stage"], "completed", "{job}");
    let started = registering
        .await
        .unwrap()
        .expect("the host was not started");
    assert_eq!(job["instance_id"], started.as_str());
    assert_eq!(adapter.import_calls().len(), 1);
}
