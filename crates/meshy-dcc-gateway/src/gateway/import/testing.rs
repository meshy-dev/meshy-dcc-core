//! Test support for the import routes (`test-support` feature).
//!
//! The golden HTTP contract of `targets`, `import`, `jobs/{id}` and
//! `jobs/{id}/resolve`: every surface that serves the import routes runs
//! [`run_shared_cases`] against the same [`ContractFixture`] and compares the
//! records with [`IMPORT_CONTRACT_GOLDEN`].
//!
//! Every case sends one request and records the status, the response body and
//! the arguments the mock adapter received. Values that change from run to run
//! (ports, job ids, staging paths, durations) are masked. Set
//! `UPDATE_IMPORT_CONTRACT=1` to rewrite a golden file.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, header};
use axum::routing::{get, post};
use serde_json::{Map, Value, json};
use tokio::sync::{RwLock, broadcast, watch};
use tower::ServiceExt;
use uuid::Uuid;

use meshy_dcc_cloud::SignIn;
use meshy_dcc_cloud::import_params::AnimationNames;
use meshy_dcc_cloud::redeem::{
    RedeemAnswer, RedeemFailure, RedeemFuture, RedeemedAsset, TicketRedeemer,
};
use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::ServiceEntry;

use crate::gateway::state::GatewayState;

use super::AssetFetcher;
use super::host::GatewayImportHost;
use super::service::ImportService;
use super::types::InstalledDccInfo;

/// The golden records every import surface must produce.
pub const IMPORT_CONTRACT_GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/import-http-contract.json"
);

pub(crate) const BLENDER_ID: &str = "11111111-1111-4111-8111-111111111111";
const PAINTER_ID: &str = "22222222-2222-4222-8222-222222222222";
const HOUDINI_A_ID: &str = "33330000-0000-4000-8000-000000000001";
const HOUDINI_B_ID: &str = "33331111-0000-4000-8000-000000000002";

/// A valid import ticket, different for each `n`.
#[must_use]
pub fn ticket(n: u32) -> String {
    format!("mdt_{n:0>43}")
}

/// How [`MockRedeemer`] answers a ticket.
#[derive(Debug, Clone)]
pub enum MockAnswer {
    /// Redeemed for this download URL, a GLB without animation.
    Url(String),
    /// Redeemed for this download URL in `format`.
    Asset {
        url: String,
        format: String,
        animation: bool,
    },
    /// Redeemed for this download URL of a skinned model in `format` that
    /// carries these animations.
    Skinned {
        url: String,
        format: String,
        animations: Vec<String>,
    },
    /// Meshy is still preparing the file: ask again after this long.
    Preparing(Duration),
    Fail(RedeemFailure),
    /// This answer, after this long.
    After(Duration, Box<MockAnswer>),
    /// Run the hook, then give this answer, within the same poll.
    Hook(MockHook, Box<MockAnswer>),
    /// Never answers.
    Hang,
}

/// Something [`MockAnswer::Hook`] does while a redeem is answered.
#[derive(Clone)]
pub struct MockHook(pub Arc<dyn Fn() + Send + Sync>);

impl std::fmt::Debug for MockHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MockHook")
    }
}

/// One redeem [`MockRedeemer`] was asked for.
#[derive(Debug, Clone)]
pub struct MockRedeem {
    pub ticket: String,
    pub formats: Vec<String>,
    /// When it was asked (the test clock).
    pub at: tokio::time::Instant,
}

/// A [`TicketRedeemer`] for tests: a settable local sign-in and scripted
/// answers per ticket (an unknown ticket has expired). Records every redeem
/// it was asked for.
pub struct MockRedeemer {
    sign_in: parking_lot::Mutex<SignIn>,
    answers: parking_lot::Mutex<HashMap<String, VecDeque<MockAnswer>>>,
    redeemed: parking_lot::Mutex<Vec<MockRedeem>>,
}

impl MockRedeemer {
    /// Signed in.
    #[must_use]
    pub fn signed_in() -> Arc<Self> {
        Arc::new(Self {
            sign_in: parking_lot::Mutex::new(SignIn::SignedIn {
                id: "sign-in-1".to_string(),
            }),
            answers: parking_lot::Mutex::default(),
            redeemed: parking_lot::Mutex::default(),
        })
    }

    /// The local sign-in from now on: [`SignIn::SignedOut`] makes ticket
    /// jobs wait without asking, another sign-in makes waiting jobs ask
    /// again.
    pub fn set_sign_in(&self, sign_in: SignIn) {
        *self.sign_in.lock() = sign_in;
    }

    /// Answer every redeem of `ticket` with `answer`.
    pub fn answer(&self, ticket: &str, answer: MockAnswer) {
        self.script(ticket, [answer]);
    }

    /// Answer the redeems of `ticket` with `answers`, in order; the last one
    /// answers every redeem after it.
    pub fn script(&self, ticket: &str, answers: impl IntoIterator<Item = MockAnswer>) {
        self.answers
            .lock()
            .insert(ticket.to_string(), answers.into_iter().collect());
    }

    /// Every redeem so far, in order.
    #[must_use]
    pub fn redeems(&self) -> Vec<MockRedeem> {
        self.redeemed.lock().clone()
    }

    /// The tickets redeemed so far, in order.
    #[must_use]
    pub fn redeemed(&self) -> Vec<String> {
        self.redeems().into_iter().map(|r| r.ticket).collect()
    }

    /// The formats each redeem so far asked for, in order.
    #[must_use]
    pub fn formats_sent(&self) -> Vec<Vec<String>> {
        self.redeems().into_iter().map(|r| r.formats).collect()
    }

    fn next_answer(&self, ticket: &str) -> Option<MockAnswer> {
        let mut answers = self.answers.lock();
        let script = answers.get_mut(ticket)?;
        if script.len() > 1 {
            script.pop_front()
        } else {
            script.front().cloned()
        }
    }
}

async fn mock_answer(mut answer: Option<MockAnswer>) -> Result<RedeemAnswer, RedeemFailure> {
    loop {
        match answer {
            Some(MockAnswer::After(delay, then)) => {
                tokio::time::sleep(delay).await;
                answer = Some(*then);
            }
            Some(MockAnswer::Hook(hook, then)) => {
                (hook.0)();
                answer = Some(*then);
            }
            _ => break,
        }
    }
    let ready = |url: String, format: &str, animation: bool| {
        Ok(RedeemAnswer::Ready(RedeemedAsset {
            url,
            format: format.to_string(),
            animation,
            skeletal: None,
            animation_names: None,
            file_name: format!("model.{format}"),
            url_expires_at: "2026-12-08T12:00:00Z".to_string(),
        }))
    };
    match answer {
        Some(MockAnswer::Url(url)) => ready(url, "glb", false),
        Some(MockAnswer::Asset {
            url,
            format,
            animation,
        }) => ready(url, &format, animation),
        Some(MockAnswer::Skinned {
            url,
            format,
            animations,
        }) => ready(url, &format, !animations.is_empty()).map(|answer| match answer {
            RedeemAnswer::Ready(asset) => RedeemAnswer::Ready(RedeemedAsset {
                skeletal: Some(true),
                animation_names: Some(AnimationNames(animations)),
                ..asset
            }),
            preparing => preparing,
        }),
        Some(MockAnswer::Preparing(retry_after)) => Ok(RedeemAnswer::Preparing { retry_after }),
        Some(MockAnswer::Fail(failure)) => Err(failure),
        Some(MockAnswer::Hang) => std::future::pending().await,
        Some(MockAnswer::After(..) | MockAnswer::Hook(..)) => unreachable!("handled above"),
        None => Err(RedeemFailure::TicketExpired),
    }
}

impl TicketRedeemer for MockRedeemer {
    fn sign_in(&self) -> SignIn {
        self.sign_in.lock().clone()
    }

    fn redeem<'a>(&'a self, ticket: &'a str, formats: &'a [String]) -> RedeemFuture<'a> {
        self.redeemed.lock().push(MockRedeem {
            ticket: ticket.to_string(),
            formats: formats.to_vec(),
            at: tokio::time::Instant::now(),
        });
        let answer = self.next_answer(ticket);
        Box::pin(mock_answer(answer))
    }
}

/// A gateway state over the registry in `registry_dir`, with no listeners.
#[must_use]
pub fn gateway_state(registry_dir: &Path) -> GatewayState {
    let registry = Arc::new(FileRegistry::new(registry_dir).expect("test registry"));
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
        server_name: "meshy-dcc-gateway".into(),
        server_version: "0.2.4".into(),
        own_host: "127.0.0.1".into(),
        own_port: 19765,
        http_client: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("test http client"),
        no_redirect_http_client: crate::gateway::state::default_no_redirect_http_client(),
        readiness_cache: Arc::new(crate::gateway::state::ReadinessCache::default()),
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

/// Serve `router` on a loopback port until the returned sender is dropped.
pub async fn spawn(router: Router) -> (u16, tokio::sync::oneshot::Sender<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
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

/// Record the path of a request to the mock CDN.
async fn count_request(
    axum::extract::State(paths): axum::extract::State<Arc<parking_lot::Mutex<Vec<String>>>>,
    request: Request<Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    paths.lock().push(request.uri().path().to_string());
    next.run(request).await
}

/// A zip holding `entries` (name, bytes), compressed.
fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in entries {
            zip.start_file(*name, opts).expect("zip entry");
            zip.write_all(bytes).expect("zip write");
        }
        zip.finish().expect("zip finish");
    }
    buf.into_inner()
}

/// Mock CDN, mock adapters and the arguments the adapters received.
pub struct ContractFixture {
    cdn_port: u16,
    cdn_paths: Arc<parking_lot::Mutex<Vec<String>>>,
    adapter_ports: Vec<u16>,
    staging_root: PathBuf,
    seen: Arc<parking_lot::Mutex<Vec<Value>>>,
    _stops: Vec<tokio::sync::oneshot::Sender<()>>,
    _dirs: Vec<tempfile::TempDir>,
}

fn zip_with_textures() -> Vec<u8> {
    use std::io::Write;
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("model.fbx", opts).expect("zip entry");
        zip.write_all(b"Kaydara FBX Binary  \x00fbx-bytes")
            .expect("zip write");
        zip.start_file("textures/base_color.png", opts)
            .expect("zip entry");
        zip.write_all(b"\x89PNG\r\n\x1a\npng-bytes")
            .expect("zip write");
        zip.finish().expect("zip finish");
    }
    buf.into_inner()
}

/// Adapter MCP endpoint: answers `load_skill`, and its declared scene import
/// tool as a scene host (`painter == false`) or a single-project host.
fn mock_adapter(
    label: &'static str,
    painter: bool,
    seen: Arc<parking_lot::Mutex<Vec<Value>>>,
) -> Router {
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
                    let imported = |nodes: Value| {
                        text(json!({
                            "success": true,
                            "message": "imported",
                            "context": {
                                "success": true,
                                "imported_nodes": nodes,
                                "warnings": [],
                                "extra": {}
                            }
                        }))
                    };
                    let result = match tool.as_str() {
                        "load_skill" => text(json!({"loaded": true})),
                        name if name == scene_import_tool(label) => {
                            seen.lock()
                                .push(json!({"adapter": label, "arguments": args.clone()}));
                            if painter {
                                if args["extra"]["conflict_policy"] == "ask" {
                                    text(json!({
                                        "success": false,
                                        "message": "A project is open with unsaved changes",
                                        "context": {
                                            "success": false,
                                            "imported_nodes": [],
                                            "error_message": "A project is open with unsaved changes",
                                            "extra": {"needs_action": {
                                                "code": "project_already_open",
                                                "message": "A project is open with unsaved changes",
                                                "details": {
                                                    "dirty": false,
                                                    "file_name": "hero.spp",
                                                    "allowed_policies": ["close_and_new", "import_resource"]
                                                }
                                            }}
                                        }
                                    }))
                                } else {
                                    imported(json!(["Material_01"]))
                                }
                            } else if args["descriptor"]["asset_id"] == "Slow" {
                                // An import that takes a while.
                                tokio::time::sleep(Duration::from_secs(3)).await;
                                imported(json!(["Slow"]))
                            } else if args["descriptor"]["asset_id"] == "Broken" {
                                json!({
                                    "content": [{"type": "text", "text": json!({
                                        "success": false,
                                        "message": "mock adapter refused the asset",
                                        "context": {
                                            "success": false,
                                            "imported_nodes": [],
                                            "error_message": "mock adapter refused the asset"
                                        }
                                    }).to_string()}],
                                    "isError": true
                                })
                            } else if let Some(answer) = failed_import(
                                args["descriptor"]["asset_id"].as_str().unwrap_or(""),
                            ) {
                                text(answer)
                            } else if let Some(names) = args["extra"]["animation_names"].as_array()
                            {
                                text(imported_animations(&args["descriptor"]["asset_id"], names))
                            } else {
                                imported(json!([args["descriptor"]["asset_id"].clone()]))
                            }
                        }
                        _ => text(json!({})),
                    };
                    axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result}))
                }
            }),
        )
}

/// What the mock adapter answers an import of `model` with the animations
/// `names`, as a connector that checks what it imported: every one, or only
/// the first of a model named `Partial`.
fn imported_animations(model: &Value, names: &[Value]) -> Value {
    let imported = if model == "Partial" {
        &names[..1]
    } else {
        names
    };
    let (count, expected) = (imported.len(), names.len());
    let warnings = if count < expected {
        json!([{
            "code": "missing_animations",
            "message": format!("{count} of {expected} animations were imported"),
        }])
    } else {
        json!([])
    };
    json!({
        "success": true,
        "message": "imported",
        "context": {
            "success": true,
            "imported_nodes": [model],
            "warnings": warnings,
            "extra": {
                "imported_animations": imported,
                "imported_animation_count": count,
                "expected_animation_count": expected,
            },
        },
    })
}

/// What the mock adapter answers an import of the model `name` that does
/// not import, as connectors answer: an error code, an exception, a message
/// naming the user and a local path, or nothing at all.
fn failed_import(name: &str) -> Option<Value> {
    const PATH: &str = "/Users/alice/Secret Scene/hero.fbx";
    let nothing = json!({"success": false, "imported_nodes": [], "error_message": "no objects"});
    let answer = match name {
        // A connector that found nothing to import in the file.
        "Empty" => json!({
            "success": false,
            "message": format!("nothing was imported from {PATH}"),
            "error": "nothing_imported",
            "context": nothing,
        }),
        // Success, with nothing read back.
        "Blank" => json!({
            "success": true,
            "message": "imported",
            "context": {"success": true, "imported_nodes": [], "warnings": [], "extra": {}},
        }),
        // An exception the connector caught as it is (`skill_exception`).
        "Crash" => json!({
            "success": false,
            "message": format!("Error: [Errno 13] Permission denied: '{PATH}' (user alice)"),
            "error": "PermissionError",
            "context": {
                "error_type": "PermissionError",
                "traceback": format!("Traceback:\n  File \"{PATH}\", line 1\nPermissionError: alice"),
            },
            "_meta": {"dcc.error": {
                "type": "PermissionError",
                "message": format!("Permission denied: '{PATH}'"),
            }},
        }),
        // A code, with the class of the exception behind it.
        "Coded" => json!({
            "success": false,
            "message": format!("import failed for alice: {PATH}"),
            "error": "import_failed",
            "context": nothing,
            "_meta": {"dcc.error": {"type": "RuntimeError", "message": "alice"}},
        }),
        // A sentence where the code belongs.
        "Prose" => json!({
            "success": false,
            "message": "bpy could not be imported",
            "error": format!("bpy could not be imported for alice at {PATH}"),
            "context": nothing,
        }),
        // No result at all.
        "Silent" => json!({}),
        _ => return None,
    };
    Some(answer)
}

/// The scene import tool the mock adapter `label` declares.
fn scene_import_tool(label: &str) -> String {
    format!("{label}_import_to_scene__import_to_scene")
}

/// A `scene_import` declaration of the mock adapter `label`.
fn scene_import(label: &str, formats: &[&str], animation: bool, project_options: bool) -> Value {
    json!({"scene_import": {
        "version": 1,
        "skill": format!("{label}-import-to-scene"),
        "tool": scene_import_tool(label),
        "formats": formats,
        "accepts_animation": animation,
        "max_file_size_mb": 64,
        "supports_project_open_options": project_options
    }})
}

fn entry(dcc: &str, id: &str, port: u16, name: &str, capabilities: Option<Value>) -> ServiceEntry {
    let mut entry = ServiceEntry::new(dcc, "127.0.0.1", port);
    // Registered long enough ago that a missing declaration is final.
    entry.registered_at = std::time::SystemTime::now() - Duration::from_secs(120);
    entry.instance_id = Uuid::parse_str(id).expect("fixture instance id");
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

/// Installed hosts of the fixture: a launchable global host, a per-project
/// host, a host that cannot be launched, and a launchable host the bundled
/// catalog does not know (its confirmed launch fails at once).
#[must_use]
pub fn installed_hosts() -> Vec<InstalledDccInfo> {
    let host = |dcc: &str, name: &str, per_project: bool, can_auto_launch: bool| InstalledDccInfo {
        dcc_type: dcc.into(),
        display_name: name.into(),
        adapter_version: Some("0.1.0".into()),
        per_project,
        can_auto_launch,
        installed: true,
        ..InstalledDccInfo::default()
    };
    vec![
        host("maya", "Maya", false, true),
        host("unity", "Unity", true, false),
        host("zbrush", "ZBrush", false, false),
        host("testhost", "Test Host", false, true),
    ]
}

impl ContractFixture {
    /// Start the mock CDN and adapters and register the adapters in `gs`.
    pub async fn start(gs: &GatewayState) -> Self {
        let staging = tempfile::tempdir().expect("staging dir");
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let cdn_paths = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let zip_bytes = zip_with_textures();
        let flaky_count = Arc::new(AtomicUsize::new(0));
        let throttled_count = Arc::new(AtomicUsize::new(0));
        let broken_count = Arc::new(AtomicUsize::new(0));
        let glb = |tail: &str| [&b"glTF\x02\x00\x00\x00"[..], tail.as_bytes()].concat();
        let traversal = zip_of(&[("../escape.glb", &glb("escape"))]);
        let bomb = zip_of(&[("model.glb", &[0u8; 3 * 1024 * 1024])]);
        let (cdn_port, cdn_stop) = spawn(
            Router::new()
                .route(
                    "/hero.glb",
                    get(|| async { b"glTF\x02\x00\x00\x00hero-bytes".to_vec() }),
                )
                .route(
                    "/bundle.zip",
                    get(move || {
                        let bytes = zip_bytes.clone();
                        async move { bytes }
                    }),
                )
                .route(
                    "/missing.glb",
                    get(|| async { axum::http::StatusCode::NOT_FOUND }),
                )
                // Fails twice, then serves the model.
                .route(
                    "/flaky.glb",
                    get(move || {
                        let failed = flaky_count.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if failed < 2 {
                                Err(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                            } else {
                                Ok(b"glTF\x02\x00\x00\x00flaky-bytes".to_vec())
                            }
                        }
                    }),
                )
                .route(
                    "/down.glb",
                    get(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
                )
                // Rate-limited twice, asking for 4 seconds, then serves.
                .route(
                    "/throttled.glb",
                    get(move || {
                        let throttled = throttled_count.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if throttled < 2 {
                                Err((
                                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                                    [(header::RETRY_AFTER, "4")],
                                ))
                            } else {
                                Ok(b"glTF\x02\x00\x00\x00throttled-bytes".to_vec())
                            }
                        }
                    }),
                )
                .route(
                    "/forbidden.glb",
                    get(|| async { axum::http::StatusCode::FORBIDDEN }),
                )
                // The connection drops halfway through the body twice, then
                // the model is served.
                .route(
                    "/broken.glb",
                    get(move || {
                        let broken = broken_count.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if broken < 2 {
                                Body::from_stream(futures::stream::iter([
                                    Ok(axum::body::Bytes::from_static(b"glTF\x02\x00")),
                                    Err(std::io::Error::other("connection lost")),
                                ]))
                            } else {
                                Body::from(&b"glTF\x02\x00\x00\x00broken-bytes"[..])
                            }
                        }
                    }),
                )
                .route("/hang.glb", get(std::future::pending::<Vec<u8>>))
                // Sends the start of the file, then nothing more.
                .route(
                    "/slow.glb",
                    get(|| async {
                        let start = futures::stream::once(async {
                            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(
                                b"glTF\x02\x00\x00\x00slow",
                            ))
                        });
                        Body::from_stream(futures::StreamExt::chain(
                            start,
                            futures::stream::pending(),
                        ))
                    }),
                )
                // Larger than the fetcher's 1 MiB.
                .route("/huge.glb", get(|| async { vec![0u8; 1536 * 1024] }))
                .route(
                    "/redirect.glb",
                    get(|| async {
                        axum::response::Redirect::temporary("https://evil.example/model.glb")
                    }),
                )
                .route(
                    "/traversal.zip",
                    get(move || {
                        let bytes = traversal.clone();
                        async move { bytes }
                    }),
                )
                // Unpacks to more than the fetcher's 2 MiB.
                .route(
                    "/bomb.zip",
                    get(move || {
                        let bytes = bomb.clone();
                        async move { bytes }
                    }),
                )
                .layer(axum::middleware::from_fn_with_state(
                    cdn_paths.clone(),
                    count_request,
                )),
        )
        .await;
        let (blender_port, blender_stop) =
            spawn(mock_adapter("blender", false, seen.clone())).await;
        let (painter_port, painter_stop) = spawn(mock_adapter("painter", true, seen.clone())).await;

        let register = |entry: ServiceEntry| gs.registry.register(entry).expect("register");
        register(entry(
            "blender",
            BLENDER_ID,
            blender_port,
            "Blender-Main",
            Some(scene_import("blender", &["glb", "fbx"], true, false)),
        ));
        register(entry(
            "substance3d-painter",
            PAINTER_ID,
            painter_port,
            "Painter-Hero",
            Some(scene_import("painter", &["glb", "fbx", "obj"], false, true)),
        ));
        // Two live Houdini instances without a declaration; never called.
        register(entry("houdini", HOUDINI_A_ID, 9, "Houdini-A", None));
        register(entry("houdini", HOUDINI_B_ID, 9, "Houdini-B", None));

        Self {
            cdn_port,
            cdn_paths,
            adapter_ports: vec![blender_port, painter_port],
            staging_root: staging.path().to_path_buf(),
            seen,
            _stops: vec![cdn_stop, blender_stop, painter_stop],
            _dirs: vec![staging],
        }
    }

    /// Register another live instance in `gs`, a `dcc` that imports GLB and
    /// FBX with animation through the mock Blender adapter and declares
    /// `accepts_multiple_animations` when that is given.
    pub fn register_host(&self, gs: &GatewayState, dcc: &str, id: &str, multiple: Option<bool>) {
        let mut declaration = scene_import("blender", &["glb", "fbx"], true, false);
        if let Some(multiple) = multiple {
            declaration["scene_import"]["accepts_multiple_animations"] = json!(multiple);
        }
        gs.registry
            .register(entry(
                dcc,
                id,
                self.adapter_ports[0],
                dcc,
                Some(declaration),
            ))
            .expect("register");
    }

    /// Every import call the mock adapters received, with its arguments.
    #[must_use]
    pub fn adapter_calls(&self) -> Vec<Value> {
        self.seen.lock().clone()
    }

    /// The directories under the staging root, sorted.
    #[must_use]
    pub fn staged_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(&self.staging_root)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default();
        dirs.sort();
        dirs
    }

    /// How many requests the mock CDN received.
    #[must_use]
    pub fn cdn_requests(&self) -> usize {
        self.cdn_paths.lock().len()
    }

    /// How many requests the mock CDN received for `path`.
    #[must_use]
    pub fn cdn_requests_to(&self, path: &str) -> usize {
        self.cdn_paths.lock().iter().filter(|p| *p == path).count()
    }

    /// URL of `path` (e.g. `"/hero.glb"`) on the mock CDN.
    #[must_use]
    pub fn cdn_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.cdn_port)
    }

    /// An import service for `gs` that downloads from the mock CDN and lists
    /// [`installed_hosts`]. Each call has its own jobs.
    #[must_use]
    pub fn import_service(&self, gs: &GatewayState) -> ImportService {
        let host =
            GatewayImportHost::new(gs.clone()).with_installed_hosts(Arc::new(installed_hosts));
        let fetcher = AssetFetcher::for_loopback_test(
            vec!["127.0.0.1".to_string()],
            Some(vec![self.cdn_port]),
            self.staging_root.clone(),
            1024 * 1024,
            2 * 1024 * 1024,
        );
        ImportService::new(Arc::new(host), fetcher)
            .with_ui_url(Some(format!("http://127.0.0.1:{}/admin", gs.own_port)))
    }

    /// Replace every run-specific value in `value` with a stable placeholder.
    pub fn mask(&self, value: &mut Value) {
        match value {
            Value::String(s) => *s = self.mask_staged(s).unwrap_or_else(|| self.mask_str(s)),
            Value::Array(items) => items.iter_mut().for_each(|v| self.mask(v)),
            Value::Object(map) => {
                map.remove("duration_ms");
                // Connectors published for this system differ by system; the
                // catalog's own tests check them.
                if let Some(commands) = map.get_mut("install_commands") {
                    *commands = json!("<connectors published for this system>");
                }
                map.values_mut().for_each(|v| self.mask(v));
            }
            _ => {}
        }
    }

    /// A staged file's path, without the unique directory of its job.
    fn mask_staged(&self, raw: &str) -> Option<String> {
        let rel = Path::new(raw).strip_prefix(&self.staging_root).ok()?;
        let rel = rel
            .components()
            .skip(1)
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        Some(format!("<staging>/{rel}"))
    }

    fn mask_str(&self, raw: &str) -> String {
        let mut s = raw.replace(&format!("127.0.0.1:{}", self.cdn_port), "127.0.0.1:<cdn>");
        for (i, port) in self.adapter_ports.iter().enumerate() {
            s = s.replace(
                &format!("127.0.0.1:{port}"),
                &format!("127.0.0.1:<adapter{i}>"),
            );
        }
        s = s.replace(&self.staging_root.display().to_string(), "<staging>");
        // `job-<32 hex>`
        let mut out = String::with_capacity(s.len());
        let mut rest = s.as_str();
        while let Some(at) = rest.find("job-") {
            out.push_str(&rest[..at]);
            let tail = &rest[at + 4..];
            let hex = tail.bytes().take_while(u8::is_ascii_hexdigit).count();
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
}

/// Send one request from a loopback peer with a loopback `Host` and no
/// `Origin`, as the CLI does. Returns the status and the JSON body (a string
/// when the body is not JSON, `null` when empty).
pub async fn send(app: &Router, method: Method, uri: &str, body: Option<&Value>) -> (u16, Value) {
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
    let mut request = builder.body(body).expect("request");
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50_000))));
    let resp = app.clone().oneshot(request).await.expect("response");
    let status = resp.status().as_u16();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, value)
}

/// Records cases against one surface.
pub struct Recorder<'a> {
    app: &'a Router,
    prefix: &'a str,
    fx: &'a ContractFixture,
    records: Vec<Value>,
}

impl<'a> Recorder<'a> {
    /// Record requests to `app` under the route prefix `prefix`.
    #[must_use]
    pub fn new(app: &'a Router, prefix: &'a str, fx: &'a ContractFixture) -> Self {
        Self {
            app,
            prefix,
            fx,
            records: Vec::new(),
        }
    }

    /// Send one request and record it; `path` is relative to the surface prefix.
    pub async fn case(
        &mut self,
        name: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Value {
        self.fx.seen.lock().clear();
        let (status, response) = send(
            self.app,
            method.clone(),
            &format!("{}{path}", self.prefix),
            body.as_ref(),
        )
        .await;
        self.push(name, &method, path, body, status, response.clone());
        response
    }

    fn push(
        &mut self,
        name: &str,
        method: &Method,
        path: &str,
        body: Option<Value>,
        status: u16,
        response: Value,
    ) {
        let mut record = Map::new();
        record.insert("case".into(), json!(name));
        record.insert("method".into(), json!(method.as_str()));
        record.insert("path".into(), json!(self.fx.mask_str(path)));
        if let Some(body) = body {
            record.insert("request".into(), body);
        }
        record.insert("status".into(), json!(status));
        record.insert("response".into(), response);
        let mut record = Value::Object(record);
        self.fx.mask(&mut record);
        // Report the surface as `<surface>` so both surfaces share one golden file.
        let text = record.to_string().replace(self.prefix, "<surface>");
        self.records
            .push(serde_json::from_str(&text).expect("masked record"));
    }

    /// Poll a job until it leaves `running`, then record the final state and
    /// the arguments the adapters received while it ran.
    pub async fn settle(&mut self, name: &str, job_id: &str) {
        let path = format!("/jobs/{job_id}");
        let mut last = (0, Value::Null);
        for _ in 0..250 {
            last = send(
                self.app,
                Method::GET,
                &format!("{}{path}", self.prefix),
                None,
            )
            .await;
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

    /// The records so far, to adjust the last one.
    pub fn records_mut(&mut self) -> &mut Vec<Value> {
        &mut self.records
    }

    /// The records, in order.
    #[must_use]
    pub fn into_records(self) -> Vec<Value> {
        self.records
    }
}

/// Cases shared by every surface that serves the import routes.
pub async fn run_shared_cases(app: &Router, prefix: &str, fx: &ContractFixture) -> Value {
    let mut r = Recorder::new(app, prefix, fx);
    let glb = fx.cdn_url("/hero.glb");
    let base = |extra: Value| {
        let mut body = json!({"dcc_type": "blender", "url": glb, "format": "glb"});
        for (k, v) in extra.as_object().expect("object") {
            if v.is_null() {
                body.as_object_mut().expect("object").remove(k);
            } else {
                body[k] = v.clone();
            }
        }
        body
    };
    let post_import = Method::POST;

    r.case("targets", Method::GET, "/targets", None).await;

    // Validation.
    for (name, body) in [
        ("import/not-an-object", json!([])),
        ("import/not-json", json!("not json")),
        (
            "import/forbidden-field",
            base(json!({"tool_slug": "blender.exec"})),
        ),
        ("import/forbidden-path", base(json!({"path": "/tmp/a.glb"}))),
        ("import/unknown-field", base(json!({"extra": 1}))),
        ("import/missing-dcc", base(json!({"dcc_type": null}))),
        ("import/bad-dcc", base(json!({"dcc_type": "Bad Type!"}))),
        ("import/missing-format", base(json!({"format": null}))),
        ("import/bad-format", base(json!({"format": "g.lb"}))),
        ("import/missing-source", base(json!({"url": null}))),
        ("import/local-path-url", base(json!({"url": "/etc/passwd"}))),
        (
            "import/foreign-host",
            base(json!({"url": "https://evil.example/a.glb"})),
        ),
        ("import/unparsable-url", base(json!({"url": "not a url"}))),
        (
            "import/long-request-id",
            base(json!({"request_id": "r".repeat(129)})),
        ),
        ("import/numeric-request-id", base(json!({"request_id": 5}))),
        (
            "import/numeric-instance-id",
            base(json!({"instance_id": 7})),
        ),
        (
            "import/short-instance-id",
            base(json!({"instance_id": "abc"})),
        ),
        ("import/traversal-name", base(json!({"name": "../x"}))),
        ("import/numeric-name", base(json!({"name": 5}))),
        ("import/bad-animation", base(json!({"animation": "yes"}))),
        // Removed fields are unknown.
        ("import/frame-rate", base(json!({"frame_rate": 30}))),
        ("import/sim-ready", base(json!({"sim_ready": true}))),
        // An archive is not a model format.
        ("import/zip-format", base(json!({"format": "zip"}))),
        (
            "import/bad-conflict-policy",
            base(json!({"conflict_policy": "maybe"})),
        ),
        (
            "import/numeric-conflict-policy",
            base(json!({"conflict_policy": 1})),
        ),
        (
            "import/bad-auto-launch",
            base(json!({"auto_launch_confirmed": "yes"})),
        ),
        // Target selection.
        (
            "import/instance-not-found",
            base(json!({"instance_id": "ffffffff"})),
        ),
        (
            "import/ambiguous-type",
            base(json!({"dcc_type": "houdini"})),
        ),
        (
            "import/ambiguous-prefix",
            base(json!({"dcc_type": "houdini", "instance_id": "3333"})),
        ),
        (
            "import/global-host-not-running",
            base(json!({"dcc_type": "maya", "format": "fbx"})),
        ),
        (
            "import/project-host-not-running",
            base(json!({"dcc_type": "unity"})),
        ),
        (
            "import/host-not-launchable",
            base(json!({"dcc_type": "zbrush"})),
        ),
        (
            "import/adapter-not-installed",
            base(json!({"dcc_type": "cinema4d"})),
        ),
        // Checks against the target's declaration.
        ("import/unsupported-format", base(json!({"format": "obj"}))),
        (
            "import/animation-not-supported",
            base(json!({"dcc_type": "substance3d-painter", "animation": true})),
        ),
        (
            "import/adapter-upgrade-required",
            base(json!({"dcc_type": "houdini", "instance_id": "33331111"})),
        ),
    ] {
        r.case(name, post_import.clone(), "/import", Some(body))
            .await;
    }

    let jobs = [
        // Successful import on the only live Blender, with every optional field.
        (
            "import/ok",
            base(json!({
                "request_id": "req-ok",
                "name": "Hero",
                "animation": true,
                "conflict_policy": "import_resource"
            })),
        ),
        // Exact instance selection by short id; zip with textures.
        (
            "import/zip",
            base(json!({
                "request_id": "req-zip",
                "instance_id": "11111111",
                "url": fx.cdn_url("/bundle.zip"),
                "format": "fbx",
                "name": "Bundle"
            })),
        ),
        // The adapter reports a failure.
        (
            "import/adapter-error",
            base(json!({"request_id": "req-broken", "name": "Broken"})),
        ),
        // The CDN answers 404.
        (
            "import/download-error",
            base(json!({"request_id": "req-missing", "url": fx.cdn_url("/missing.glb")})),
        ),
        // A confirmed launch of a host the catalog cannot start.
        (
            "import/launch",
            base(
                json!({"request_id": "req-launch", "dcc_type": "testhost", "auto_launch_confirmed": true}),
            ),
        ),
    ];
    for (name, body) in jobs {
        let accepted = r
            .case(
                &format!("{name}-accepted"),
                post_import.clone(),
                "/import",
                Some(body),
            )
            .await;
        let job_id = accepted["job_id"].as_str().expect("job_id").to_string();
        r.settle(&format!("{name}-final"), &job_id).await;
    }

    // A request ID names one request.
    r.case(
        "import/same-request-id",
        Method::POST,
        "/import",
        Some(base(json!({
            "request_id": "req-ok",
            "name": "Hero",
            "animation": true,
            "conflict_policy": "import_resource"
        }))),
    )
    .await;
    r.case(
        "import/request-id-conflict",
        Method::POST,
        "/import",
        Some(base(json!({"request_id": "req-ok", "format": "fbx"}))),
    )
    .await;

    // Single-project host: needs_action, then resolve.
    let accepted = r
        .case(
            "import/needs-action-accepted",
            post_import,
            "/import",
            Some(base(json!({
                "request_id": "req-painter",
                "dcc_type": "substance3d-painter",
                "name": "HeroPaint"
            }))),
        )
        .await;
    let job_id = accepted["job_id"].as_str().expect("job_id").to_string();
    r.settle("import/needs-action-final", &job_id).await;
    let resolve = format!("/jobs/{job_id}/resolve");
    r.case(
        "resolve/ask-policy",
        Method::POST,
        &resolve,
        Some(json!({"conflict_policy": "ask"})),
    )
    .await;
    r.case(
        "resolve/unknown-field",
        Method::POST,
        &resolve,
        Some(json!({"conflict_policy": "close_and_new", "x": 1})),
    )
    .await;
    r.case(
        "resolve/accepted",
        Method::POST,
        &resolve,
        Some(json!({"conflict_policy": "close_and_new"})),
    )
    .await;
    r.settle("resolve/final", &job_id).await;
    r.case(
        "resolve/not-awaiting",
        Method::POST,
        &resolve,
        Some(json!({"conflict_policy": "import_resource"})),
    )
    .await;

    // Cancel ends a waiting job.
    let accepted = r
        .case(
            "import/cancel-accepted",
            Method::POST,
            "/import",
            Some(base(json!({
                "request_id": "req-painter-cancel",
                "dcc_type": "substance3d-painter",
                "name": "HeroPaint"
            }))),
        )
        .await;
    let job_id = accepted["job_id"].as_str().expect("job_id").to_string();
    r.settle("import/cancel-needs-action", &job_id).await;
    r.case(
        "resolve/cancel",
        Method::POST,
        &format!("/jobs/{job_id}/resolve"),
        Some(json!({"conflict_policy": "cancel"})),
    )
    .await;

    r.case("jobs/unknown", Method::GET, "/jobs/job-unknown", None)
        .await;
    r.case(
        "resolve/unknown-job",
        Method::POST,
        "/jobs/job-unknown/resolve",
        Some(json!({"conflict_policy": "close_and_new"})),
    )
    .await;

    Value::Array(r.into_records())
}

/// Compare `actual` with the golden records at `path`, case by case.
///
/// # Panics
///
/// A case differs, the number of cases differs, or the golden file is missing.
pub fn assert_golden(path: &str, actual: &Value) {
    let pretty = serde_json::to_string_pretty(actual).expect("json") + "\n";
    if std::env::var_os("UPDATE_IMPORT_CONTRACT").is_some() {
        std::fs::create_dir_all(Path::new(path).parent().expect("parent")).expect("mkdir");
        std::fs::write(path, &pretty).expect("write golden");
        return;
    }
    let expected = std::fs::read_to_string(path).unwrap_or_else(|err| {
        panic!("read golden {path}: {err}; run with UPDATE_IMPORT_CONTRACT=1")
    });
    let expected: Value = serde_json::from_str(&expected).expect("golden json");
    let (Value::Array(exp), Value::Array(act)) = (&expected, actual) else {
        panic!("golden files hold arrays");
    };
    for (e, a) in exp.iter().zip(act.iter()) {
        assert_eq!(
            e,
            a,
            "case {} differs\nexpected: {}\nactual:   {}",
            e["case"],
            serde_json::to_string_pretty(e).unwrap_or_default(),
            serde_json::to_string_pretty(a).unwrap_or_default()
        );
    }
    assert_eq!(exp.len(), act.len(), "number of cases differs");
}
