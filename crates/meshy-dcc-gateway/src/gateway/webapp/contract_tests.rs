//! Golden HTTP contract for the import surface (`targets`, `import`,
//! `jobs/{id}`, `jobs/{id}/resolve`).
//!
//! Every case sends one request and records the status, the response body and
//! the arguments the mock adapter received. Values that change from run to run
//! (ports, job ids, staging paths, durations) are masked. The records must
//! match the committed golden file; set `UPDATE_IMPORT_CONTRACT=1` to rewrite it.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, header};
use axum::routing::{get, post};
use serde_json::{Map, Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use meshy_dcc_transport::discovery::types::ServiceEntry;

use super::WebappState;
use super::asset_fetcher::AssetFetcher;
use super::core_adapter::CoreAdapterExecutor;
use super::jobs::WebappJobStore;
use super::legacy_bridge::LegacyBridgeExecutor;
use super::tests::make_gateway_state;
use super::types::InstalledDccInfo;
use crate::gateway::router::build_gateway_router_with_webapp;

const BLENDER_ID: &str = "11111111-1111-4111-8111-111111111111";
const PAINTER_ID: &str = "22222222-2222-4222-8222-222222222222";
const HOUDINI_A_ID: &str = "33330000-0000-4000-8000-000000000001";
const HOUDINI_B_ID: &str = "33331111-0000-4000-8000-000000000002";

const SHARED_GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/import-http-contract.json"
);
const SWITCH_GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/webapp-v1-switch-contract.json"
);

/// Mock CDN, mock adapters and the arguments the adapters received.
struct Fixture {
    cdn_port: u16,
    adapter_ports: Vec<u16>,
    staging_root: std::path::PathBuf,
    seen: Arc<parking_lot::Mutex<Vec<Value>>>,
    _stops: Vec<tokio::sync::oneshot::Sender<()>>,
    _dirs: Vec<tempfile::TempDir>,
}

async fn spawn(router: Router) -> (u16, tokio::sync::oneshot::Sender<()>) {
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

fn zip_with_textures() -> Vec<u8> {
    use std::io::Write;
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("model.fbx", opts).unwrap();
        zip.write_all(b"Kaydara FBX Binary  \x00fbx-bytes").unwrap();
        zip.start_file("textures/base_color.png", opts).unwrap();
        zip.write_all(b"\x89PNG\r\n\x1a\npng-bytes").unwrap();
        zip.finish().unwrap();
    }
    buf.into_inner()
}

/// Adapter MCP endpoint: answers `load_skill`, and `meshy_import__import_asset`
/// as a scene host (`painter == false`) or a single-project host.
fn mock_adapter(label: &'static str, painter: bool, seen: Arc<parking_lot::Mutex<Vec<Value>>>) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route(
            "/mcp",
            post(move |axum::Json(rpc): axum::Json<Value>| {
                let seen = seen.clone();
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
                    let text = |body: Value| {
                        json!({"content": [{"type": "text", "text": body.to_string()}], "isError": false})
                    };
                    let result = match tool.as_str() {
                        "load_skill" => text(json!({"loaded": true})),
                        "meshy_import__import_asset" => {
                            seen.lock().push(json!({"adapter": label, "arguments": args.clone()}));
                            if painter {
                                if args["conflict_policy"] == "ask" {
                                    text(json!({
                                        "status": "needs_action",
                                        "code": "project_already_open",
                                        "message": "A project is open with unsaved changes",
                                        "dirty": true,
                                        "allowed_policies": ["close_and_new", "import_resource"]
                                    }))
                                } else {
                                    text(json!({
                                        "status": "ok",
                                        "readback": {"texture_sets": ["Material_01"], "dirty": false}
                                    }))
                                }
                            } else if args["name"] == "Broken" {
                                json!({
                                    "content": [{"type": "text", "text": json!({
                                        "success": false,
                                        "code": "import_failed_test",
                                        "error": "mock adapter refused the asset",
                                        "retryable": false
                                    }).to_string()}],
                                    "isError": true
                                })
                            } else {
                                text(json!({
                                    "status": "ok",
                                    "message": "imported",
                                    "readback": {"imported_objects": [args["name"].clone()], "verified": true}
                                }))
                            }
                        }
                        _ => text(json!({})),
                    };
                    axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result}))
                }
            }),
        )
}

fn entry(dcc: &str, id: &str, port: u16, name: &str, capabilities: Option<Value>) -> ServiceEntry {
    let mut entry = ServiceEntry::new(dcc, "127.0.0.1", port);
    entry.instance_id = Uuid::parse_str(id).unwrap();
    entry.version = Some("1.0".into());
    entry.adapter_version = Some("0.1.0".into());
    entry.display_name = Some(name.into());
    entry
        .metadata
        .insert("mcp_url".into(), format!("http://127.0.0.1:{port}/mcp"));
    if let Some(capabilities) = capabilities {
        entry.extras.insert("capabilities".into(), capabilities);
    }
    entry
}

fn installed_hosts() -> Vec<InstalledDccInfo> {
    let host = |dcc: &str, name: &str, per_project: bool, can_auto_launch: bool| InstalledDccInfo {
        dcc_type: dcc.into(),
        display_name: name.into(),
        adapter_version: Some("0.1.0".into()),
        per_project,
        can_auto_launch,
        installed: true,
    };
    vec![
        host("maya", "Maya", false, true),
        host("unity", "Unity", true, false),
        host("zbrush", "ZBrush", false, false),
        // Not in the bundled catalog: a confirmed launch fails at once.
        host("testhost", "Test Host", false, true),
    ]
}

/// Start the mock CDN and adapters and register the adapters in `gs`.
async fn fixture(gs: &crate::gateway::state::GatewayState) -> Fixture {
    let staging = tempfile::tempdir().unwrap();
    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let zip_bytes = zip_with_textures();
    let (cdn_port, cdn_stop) = spawn(
        Router::new()
            .route("/hero.glb", get(|| async { b"glTF\x02\x00\x00\x00hero-bytes".to_vec() }))
            .route("/bundle.zip", get(move || {
                let bytes = zip_bytes.clone();
                async move { bytes }
            }))
            .route(
                "/missing.glb",
                get(|| async { axum::http::StatusCode::NOT_FOUND }),
            ),
    )
    .await;
    let (blender_port, blender_stop) = spawn(mock_adapter("blender", false, seen.clone())).await;
    let (painter_port, painter_stop) = spawn(mock_adapter("painter", true, seen.clone())).await;

    gs.registry
        .register(entry(
            "blender",
            BLENDER_ID,
            blender_port,
            "Blender-Main",
            Some(json!({"meshy_import": {
                "skill": "meshy-import",
                "tool": "meshy_import__import_asset",
                "formats": ["glb", "fbx"],
                "accepts_animation": true,
                "max_file_size_mb": 64,
                "readback_guaranteed": true,
                "supports_project_open_options": false
            }})),
        ))
        .unwrap();
    gs.registry
        .register(entry(
            "substance3d-painter",
            PAINTER_ID,
            painter_port,
            "Painter-Hero",
            Some(json!({"meshy_import": {
                "skill": "meshy-import",
                "tool": "meshy_import__import_asset",
                "formats": ["glb", "fbx", "obj"],
                "supports_project_open_options": true
            }})),
        ))
        .unwrap();
    // Two live Houdini instances without import metadata; never called.
    gs.registry
        .register(entry("houdini", HOUDINI_A_ID, 9, "Houdini-A", None))
        .unwrap();
    gs.registry
        .register(entry("houdini", HOUDINI_B_ID, 9, "Houdini-B", None))
        .unwrap();

    Fixture {
        cdn_port,
        adapter_ports: vec![blender_port, painter_port],
        staging_root: staging.path().to_path_buf(),
        seen,
        _stops: vec![cdn_stop, blender_stop, painter_stop],
        _dirs: vec![staging],
    }
}

fn loopback_fetcher(fx: &Fixture) -> AssetFetcher {
    AssetFetcher::for_loopback_test(
        vec!["127.0.0.1".to_string()],
        Some(vec![fx.cdn_port]),
        fx.staging_root.clone(),
        1024 * 1024,
        2 * 1024 * 1024,
    )
}

/// Replace every run-specific value in `value` with a stable placeholder.
fn mask(value: &mut Value, fx: &Fixture) {
    match value {
        Value::String(s) => *s = mask_str(s, fx),
        Value::Array(items) => items.iter_mut().for_each(|v| mask(v, fx)),
        Value::Object(map) => {
            map.remove("duration_ms");
            for (key, v) in map.iter_mut() {
                if matches!(key.as_str(), "path" | "texture_dir")
                    && let Value::String(s) = v
                {
                    // Staged files live under a unique directory per job.
                    let p = std::path::Path::new(s.as_str());
                    let rel = p
                        .strip_prefix(&fx.staging_root)
                        .ok()
                        .map(|rel| rel.components().skip(1).collect::<std::path::PathBuf>());
                    *s = match rel {
                        Some(rel) => format!("<staging>/{}", rel.display()),
                        None => mask_str(s, fx),
                    };
                    continue;
                }
                mask(v, fx);
            }
        }
        _ => {}
    }
}

fn mask_str(raw: &str, fx: &Fixture) -> String {
    let mut s = raw.replace(&format!("127.0.0.1:{}", fx.cdn_port), "127.0.0.1:<cdn>");
    for (i, port) in fx.adapter_ports.iter().enumerate() {
        s = s.replace(&format!("127.0.0.1:{port}"), &format!("127.0.0.1:<adapter{i}>"));
    }
    s = s.replace(&fx.staging_root.display().to_string(), "<staging>");
    // `job-<32 hex>`
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(at) = rest.find("job-") {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 4..];
        let hex = tail
            .bytes()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        if hex == 32 {
            out.push_str("<job>");
            rest = &tail[32..];
        } else {
            out.push_str("job-");
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<&Value>) -> (u16, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:19765")
        .header(header::ACCEPT, "application/json");
    let body = match body {
        Some(Value::String(raw)) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(raw.clone())
        }
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let resp = app.clone().oneshot(builder.body(body).unwrap()).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, value)
}

struct Recorder<'a> {
    app: &'a Router,
    prefix: &'a str,
    fx: &'a Fixture,
    records: Vec<Value>,
}

impl Recorder<'_> {
    /// Send one request and record it; `path` is relative to the surface prefix.
    async fn case(&mut self, name: &str, method: Method, path: &str, body: Option<Value>) -> Value {
        self.fx.seen.lock().clear();
        let (status, response) =
            send(self.app, method.clone(), &format!("{}{path}", self.prefix), body.as_ref()).await;
        self.push(name, &method, path, body, status, response.clone());
        response
    }

    fn push(&mut self, name: &str, method: &Method, path: &str, body: Option<Value>, status: u16, response: Value) {
        let mut record = Map::new();
        record.insert("case".into(), json!(name));
        record.insert("method".into(), json!(method.as_str()));
        record.insert("path".into(), json!(mask_str(path, self.fx)));
        if let Some(body) = body {
            record.insert("request".into(), body);
        }
        record.insert("status".into(), json!(status));
        record.insert("response".into(), response);
        let mut record = Value::Object(record);
        mask(&mut record, self.fx);
        // Report the surface as `<surface>` so both surfaces share one golden file.
        let text = record.to_string().replace(self.prefix, "<surface>");
        self.records.push(serde_json::from_str(&text).unwrap());
    }

    /// Poll a job until it leaves `running`, then record the final state and
    /// the arguments the adapters received while it ran.
    async fn settle(&mut self, name: &str, job_id: &str) {
        let path = format!("/jobs/{job_id}");
        let mut last = (0, Value::Null);
        for _ in 0..250 {
            last = send(self.app, Method::GET, &format!("{}{path}", self.prefix), None).await;
            if last.1["status"] != "running" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut response = last.1;
        let calls: Vec<Value> = self.fx.seen.lock().clone();
        if let Value::Object(ref mut map) = response {
            map.insert("_adapter_calls".into(), Value::Array(calls));
        }
        self.push(name, &Method::GET, &path, None, last.0, response);
    }
}

/// Cases shared by every surface that serves the import routes.
async fn run_shared_cases(app: &Router, prefix: &str, fx: &Fixture) -> Value {
    let mut r = Recorder {
        app,
        prefix,
        fx,
        records: Vec::new(),
    };
    let cdn = format!("http://127.0.0.1:{}", fx.cdn_port);
    let glb = format!("{cdn}/hero.glb");
    let base = |extra: Value| {
        let mut body = json!({"dcc_type": "blender", "url": glb, "format": "glb"});
        for (k, v) in extra.as_object().unwrap() {
            if v.is_null() {
                body.as_object_mut().unwrap().remove(k);
            } else {
                body[k] = v.clone();
            }
        }
        body
    };

    r.case("targets", Method::GET, "/targets", None).await;

    // Validation.
    r.case("import/not-an-object", Method::POST, "/import", Some(json!([]))).await;
    r.case("import/not-json", Method::POST, "/import", Some(json!("not json"))).await;
    r.case("import/forbidden-field", Method::POST, "/import", Some(base(json!({"tool_slug": "blender.exec"})))).await;
    r.case("import/forbidden-path", Method::POST, "/import", Some(base(json!({"path": "/tmp/a.glb"})))).await;
    r.case("import/unknown-field", Method::POST, "/import", Some(base(json!({"extra": 1})))).await;
    r.case("import/missing-dcc", Method::POST, "/import", Some(base(json!({"dcc_type": null})))).await;
    r.case("import/bad-dcc", Method::POST, "/import", Some(base(json!({"dcc_type": "Bad Type!"})))).await;
    r.case("import/missing-format", Method::POST, "/import", Some(base(json!({"format": null})))).await;
    r.case("import/bad-format", Method::POST, "/import", Some(base(json!({"format": "g.lb"})))).await;
    r.case("import/missing-url", Method::POST, "/import", Some(base(json!({"url": null})))).await;
    r.case("import/local-path-url", Method::POST, "/import", Some(base(json!({"url": "/etc/passwd"})))).await;
    r.case("import/foreign-host", Method::POST, "/import", Some(base(json!({"url": "https://evil.example/a.glb"})))).await;
    r.case("import/unparsable-url", Method::POST, "/import", Some(base(json!({"url": "not a url"})))).await;
    r.case("import/long-request-id", Method::POST, "/import", Some(base(json!({"request_id": "r".repeat(129)})))).await;
    r.case("import/numeric-request-id", Method::POST, "/import", Some(base(json!({"request_id": 5})))).await;
    r.case("import/numeric-instance-id", Method::POST, "/import", Some(base(json!({"instance_id": 7})))).await;
    r.case("import/short-instance-id", Method::POST, "/import", Some(base(json!({"instance_id": "abc"})))).await;
    r.case("import/traversal-name", Method::POST, "/import", Some(base(json!({"name": "../x"})))).await;
    r.case("import/numeric-name", Method::POST, "/import", Some(base(json!({"name": 5})))).await;
    r.case("import/bad-animation", Method::POST, "/import", Some(base(json!({"animation": "yes"})))).await;
    r.case("import/zero-frame-rate", Method::POST, "/import", Some(base(json!({"frame_rate": 0})))).await;
    r.case("import/text-frame-rate", Method::POST, "/import", Some(base(json!({"frame_rate": "30"})))).await;
    r.case("import/text-sim-ready", Method::POST, "/import", Some(base(json!({"sim_ready": "x"})))).await;
    let big: Map<String, Value> = (0..33).map(|i| (format!("k{i}"), json!(i))).collect();
    r.case("import/large-sim-ready", Method::POST, "/import", Some(base(json!({"sim_ready": big})))).await;
    r.case("import/bad-conflict-policy", Method::POST, "/import", Some(base(json!({"conflict_policy": "maybe"})))).await;
    r.case("import/numeric-conflict-policy", Method::POST, "/import", Some(base(json!({"conflict_policy": 1})))).await;
    r.case("import/bad-auto-launch", Method::POST, "/import", Some(base(json!({"auto_launch_confirmed": "yes"})))).await;

    // Target selection.
    r.case("import/instance-not-found", Method::POST, "/import", Some(base(json!({"instance_id": "ffffffff"})))).await;
    r.case("import/ambiguous-type", Method::POST, "/import", Some(base(json!({"dcc_type": "houdini"})))).await;
    r.case("import/ambiguous-prefix", Method::POST, "/import", Some(base(json!({"dcc_type": "houdini", "instance_id": "3333"})))).await;
    r.case("import/global-host-not-running", Method::POST, "/import", Some(base(json!({"dcc_type": "maya", "format": "fbx"})))).await;
    r.case("import/project-host-not-running", Method::POST, "/import", Some(base(json!({"dcc_type": "unity"})))).await;
    r.case("import/host-not-launchable", Method::POST, "/import", Some(base(json!({"dcc_type": "zbrush"})))).await;
    r.case("import/adapter-not-installed", Method::POST, "/import", Some(base(json!({"dcc_type": "cinema4d"})))).await;

    // Successful import on the only live Blender, with every optional field.
    let accepted = r
        .case(
            "import/ok-accepted",
            Method::POST,
            "/import",
            Some(base(json!({
                "request_id": "req-ok",
                "name": "Hero",
                "animation": true,
                "frame_rate": 30,
                "sim_ready": {"mass": 1},
                "conflict_policy": "import_resource"
            }))),
        )
        .await;
    r.settle("import/ok-final", accepted["job_id"].as_str().unwrap()).await;

    // Exact instance selection by short id; zip with textures.
    let accepted = r
        .case(
            "import/zip-accepted",
            Method::POST,
            "/import",
            Some(base(json!({
                "request_id": "req-zip",
                "instance_id": "11111111",
                "url": format!("{cdn}/bundle.zip"),
                "format": "fbx",
                "name": "Bundle"
            }))),
        )
        .await;
    r.settle("import/zip-final", accepted["job_id"].as_str().unwrap()).await;

    // The adapter reports a failure.
    let accepted = r
        .case(
            "import/adapter-error-accepted",
            Method::POST,
            "/import",
            Some(base(json!({"request_id": "req-broken", "name": "Broken"}))),
        )
        .await;
    r.settle("import/adapter-error-final", accepted["job_id"].as_str().unwrap()).await;

    // The CDN answers 404.
    let accepted = r
        .case(
            "import/download-error-accepted",
            Method::POST,
            "/import",
            Some(base(json!({"request_id": "req-missing", "url": format!("{cdn}/missing.glb")}))),
        )
        .await;
    r.settle("import/download-error-final", accepted["job_id"].as_str().unwrap()).await;

    // A confirmed launch of a host the catalog cannot start.
    let accepted = r
        .case(
            "import/launch-accepted",
            Method::POST,
            "/import",
            Some(base(json!({"request_id": "req-launch", "dcc_type": "testhost", "auto_launch_confirmed": true}))),
        )
        .await;
    r.settle("import/launch-final", accepted["job_id"].as_str().unwrap()).await;

    // Single-project host: needs_action, then resolve.
    let accepted = r
        .case(
            "import/needs-action-accepted",
            Method::POST,
            "/import",
            Some(base(json!({
                "request_id": "req-painter",
                "dcc_type": "substance3d-painter",
                "name": "HeroPaint"
            }))),
        )
        .await;
    let job_id = accepted["job_id"].as_str().unwrap().to_string();
    r.settle("import/needs-action-final", &job_id).await;
    let resolve = format!("/jobs/{job_id}/resolve");
    r.case("resolve/ask-policy", Method::POST, &resolve, Some(json!({"conflict_policy": "ask"}))).await;
    r.case("resolve/unknown-field", Method::POST, &resolve, Some(json!({"conflict_policy": "close_and_new", "x": 1}))).await;
    r.case("resolve/accepted", Method::POST, &resolve, Some(json!({"conflict_policy": "close_and_new"}))).await;
    r.settle("resolve/final", &job_id).await;
    r.case("resolve/not-awaiting", Method::POST, &resolve, Some(json!({"conflict_policy": "import_resource"}))).await;

    r.case("jobs/unknown", Method::GET, "/jobs/job-unknown", None).await;
    r.case("resolve/unknown-job", Method::POST, "/jobs/job-unknown/resolve", Some(json!({"conflict_policy": "close_and_new"}))).await;

    Value::Array(r.records)
}

fn assert_golden(path: &str, actual: &Value) {
    let pretty = serde_json::to_string_pretty(actual).unwrap() + "\n";
    if std::env::var_os("UPDATE_IMPORT_CONTRACT").is_some() {
        std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
        std::fs::write(path, &pretty).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("read golden {path}: {err}; run with UPDATE_IMPORT_CONTRACT=1"));
    let expected: Value = serde_json::from_str(&expected).unwrap();
    let (Value::Array(exp), Value::Array(act)) = (&expected, actual) else {
        panic!("golden files hold arrays");
    };
    for (e, a) in exp.iter().zip(act.iter()) {
        assert_eq!(
            e,
            a,
            "case {} differs\nexpected: {}\nactual:   {}",
            e["case"],
            serde_json::to_string_pretty(e).unwrap(),
            serde_json::to_string_pretty(a).unwrap()
        );
    }
    assert_eq!(exp.len(), act.len(), "number of cases differs");
}

fn webapp_state(gs: &crate::gateway::state::GatewayState, fx: &Fixture, enabled: bool) -> WebappState {
    WebappState {
        gateway: gs.clone(),
        core_executor: CoreAdapterExecutor::with_installed_provider(gs.clone(), Arc::new(installed_hosts)),
        legacy_executor: LegacyBridgeExecutor::new(false, Vec::new()),
        asset_fetcher: loopback_fetcher(fx),
        jobs: WebappJobStore::new(),
        port_conflict_fallback_override: None,
        import_enabled: enabled,
    }
}

#[tokio::test]
async fn webapp_v1_import_routes_match_the_golden_contract() {
    let dir = tempfile::tempdir().unwrap();
    let gs = make_gateway_state(dir.path());
    let fx = fixture(&gs).await;
    let app = build_gateway_router_with_webapp(gs.clone(), webapp_state(&gs, &fx, true));
    let records = run_shared_cases(&app, "/webapp/v1", &fx).await;
    assert_golden(SHARED_GOLDEN, &records);
}

#[tokio::test]
async fn webapp_v1_switch_and_status_match_the_golden_contract() {
    let dir = tempfile::tempdir().unwrap();
    let gs = make_gateway_state(dir.path());
    let fx = fixture(&gs).await;
    let mut records = Vec::new();
    for enabled in [true, false] {
        let app = build_gateway_router_with_webapp(gs.clone(), webapp_state(&gs, &fx, enabled));
        let mut r = Recorder {
            app: &app,
            prefix: "/webapp/v1",
            fx: &fx,
            records: Vec::new(),
        };
        let tag = if enabled { "on" } else { "off" };
        r.case(&format!("{tag}/status"), Method::GET, "/status", None).await;
        if !enabled {
            let glb = format!("http://127.0.0.1:{}/hero.glb", fx.cdn_port);
            r.case(
                "off/import",
                Method::POST,
                "/import",
                Some(json!({"dcc_type": "blender", "url": glb, "format": "glb"})),
            )
            .await;
            r.case(
                "off/resolve",
                Method::POST,
                "/jobs/job-unknown/resolve",
                Some(json!({"conflict_policy": "close_and_new"})),
            )
            .await;
            r.case("off/jobs", Method::GET, "/jobs/job-unknown", None).await;
            r.case("off/targets-instance-count", Method::GET, "/targets", None)
                .await;
            // Keep only the count: the full targets body is in the shared golden file.
            let last = r.records.last_mut().unwrap();
            let count = last["response"]["instances"].as_array().map_or(0, Vec::len);
            last["response"] = json!({"instances": count});
        }
        records.extend(r.records);
    }
    assert_golden(SWITCH_GOLDEN, &Value::Array(records));
}
