use super::*;
use axum::body::to_bytes;
use meshy_dcc_gateway_core::policy::GatewayPolicy;
use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::sync::{RwLock, broadcast, watch};

#[derive(Default)]
struct CaptureSink(Mutex<Vec<crate::gateway::middleware::AuditEntry>>);

impl crate::gateway::middleware::AuditSink for CaptureSink {
    fn record(&self, entry: crate::gateway::middleware::AuditEntry) {
        self.0.lock().unwrap().push(entry);
    }
}

struct TransformAfter {
    text: Option<&'static str>,
    is_error: Option<bool>,
}

impl crate::gateway::middleware::AfterCallMiddleware for TransformAfter {
    fn after_call<'a>(
        &'a self,
        _ctx: &'a crate::gateway::middleware::CallContext,
        result: &'a mut crate::gateway::middleware::CallResult,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<(), crate::gateway::middleware::MiddlewareError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            if let Some(text) = self.text {
                result.text = text.to_string();
            }
            if let Some(is_error) = self.is_error {
                result.is_error = is_error;
            }
            Ok(())
        })
    }
}

struct RejectAfter;

impl crate::gateway::middleware::AfterCallMiddleware for RejectAfter {
    fn after_call<'a>(
        &'a self,
        _ctx: &'a crate::gateway::middleware::CallContext,
        _result: &'a mut crate::gateway::middleware::CallResult,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<(), crate::gateway::middleware::MiddlewareError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            Err(
                crate::gateway::middleware::MiddlewareError::PolicyViolation(
                    "image blocked".to_string(),
                ),
            )
        })
    }
}

fn test_gateway_state() -> GatewayState {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(FileRegistry::new(dir.path()).unwrap());
    let (yield_tx, _) = watch::channel(false);
    let (events_tx, _) = broadcast::channel::<String>(8);
    GatewayState {
        ingress: std::sync::Arc::new(crate::gateway::http_limits::GatewayIngressState::from_env()),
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
        server_version: env!("CARGO_PKG_VERSION").into(),
        own_host: "127.0.0.1".into(),
        own_port: 19765,
        http_client: reqwest::Client::new(),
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
        adapter_dcc: None,
        capability_index: Arc::new(crate::gateway::capability::CapabilityIndex::new()),
        search_cache: Arc::new(crate::gateway::capability::search_cache::SearchCache::new(
            Default::default(),
        )),
        event_log: Arc::new(crate::gateway::event_log::EventLog::new()),
        middleware_chain: Arc::new(crate::gateway::middleware::MiddlewareChain::new()),
        instance_diagnostics: Arc::new(
            crate::gateway::instance_diagnostics::InstanceDiagnosticsStore::new(),
        ),
        traffic_capture: Arc::new(crate::gateway::traffic::TrafficCapture::disabled()),
        search_telemetry: Arc::new(crate::gateway::search_telemetry::SearchTelemetryStore::new()),
        debug_routes_enabled: false,
        auth: std::sync::Arc::new(crate::gateway::security::GatewayAuth::disabled()),
        update_manifest_url: None,
        gateway_persist: false,
        gateway_idle_timeout_secs: 30,
        semantic_search_enabled: false,
        #[cfg(feature = "prometheus")]
        gateway_metrics: Arc::new(crate::gateway::event_log::GatewayMetrics::new()),
        #[cfg(feature = "admin-persist-sqlite")]
        admin_sqlite_lane: None,
    }
}

fn request(method: &str, id: Value, params: Option<Value>) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: Some("2.0".into()),
        id: Some(id),
        method: method.into(),
        params,
    }
}

async fn dispatch(req: &JsonRpcRequest) -> Value {
    let gs = test_gateway_state();
    dispatch_single_request(&gs, req, "test-session", &HeaderMap::new())
        .await
        .expect("request has id")
}

#[tokio::test]
async fn lifecycle_mcp_admission_reconciles_across_connections_with_typed_origin() {
    let gs = test_gateway_state();
    let project = tempfile::tempdir().unwrap();
    let metadata = json!({"agent_context":{"agent_name":"fixture-client","session_id":"session-a","turn_id":"run-a"}});
    let start = request(
        "tools/call",
        json!("start"),
        Some(json!({"name":"lifecycle",
        "arguments":{"action":"start","dcc_type":"fixture","project":project.path(),"request_id":"stable-start","timeout_ms":500},"_meta":metadata})),
    );
    let accepted = dispatch_single_request(&gs, &start, "connection-a", &HeaderMap::new())
        .await
        .unwrap();
    assert_eq!(accepted["result"]["isError"], false);
    let receipt = &accepted["result"]["structuredContent"];
    assert_eq!(receipt["state"], "accepted");
    assert_eq!(receipt["agent_context"]["session_id"], "session-a");
    assert_eq!(receipt["agent_context"]["turn_id"], "run-a");
    let query = request(
        "tools/call",
        json!("reconnect"),
        Some(json!({"name":"lifecycle",
        "arguments":{"action":"operation","request_id":"stable-start"},"_meta":metadata})),
    );
    let queried = dispatch_single_request(&gs, &query, "connection-b", &HeaderMap::new())
        .await
        .unwrap();
    assert_eq!(
        queried["result"]["structuredContent"]["operation_id"],
        receipt["operation_id"]
    );
    let replay = dispatch_single_request(&gs, &start, "connection-b", &HeaderMap::new())
        .await
        .unwrap();
    assert_eq!(
        replay["result"]["structuredContent"]["operation_id"],
        receipt["operation_id"]
    );
}

fn recording_gateway(root: &std::path::Path) -> (GatewayState, Arc<CaptureSink>) {
    let mut gs = test_gateway_state();
    gs.registry = Arc::new(FileRegistry::new(root).unwrap());
    let capture = root.join("traffic.jsonl");
    gs.traffic_capture =
        Arc::new(crate::gateway::traffic::TrafficCapture::with_jsonl_sink(&capture).unwrap());
    let sink = Arc::new(CaptureSink::default());
    let audit = Arc::new(crate::gateway::middleware::AuditMiddleware::new(
        sink.clone(),
    ));
    gs.middleware_chain = Arc::new(
        crate::gateway::middleware::MiddlewareChain::new()
            .with_before(audit.clone())
            .with_after(audit),
    );
    (gs, sink)
}

#[tokio::test]
async fn lifecycle_valid_project_stays_in_live_replies_only() {
    let root = tempfile::tempdir().unwrap();
    let (gs, sink) = recording_gateway(root.path());
    let project = root.path().join("private-launch-project");
    std::fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let calls = [
        ("lifecycle", "start"),
        ("lifecycle", "wait"),
        ("lifecycle", "operation"),
        ("lifecycle_read", "wait"),
        ("lifecycle_read", "operation"),
    ];
    for (tool, action) in calls {
        let mut args = json!({"action":action, "request_id":"visible-receipt"});
        if action == "start" {
            args["project"] = json!(project);
            // No launch plan. The accepted start finishes with a diagnostic.
            args["dcc_type"] = json!("fixture");
        }
        let req = request(
            "tools/call",
            json!(action),
            Some(json!({"name":tool,"arguments":args,
                "_meta":{"agent_context":{"actor_id":"fixture-artist"}}})),
        );
        let response = dispatch_single_request(&gs, &req, "session", &HeaderMap::new())
            .await
            .unwrap();
        let live = &response["result"]["structuredContent"];
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), *live);
        assert_eq!(live["project"], json!(project), "{response}");
        assert_eq!(live["agent_context"]["actor_id"], "fixture-artist");
        if action == "operation" {
            assert_eq!(live["state"], "failed", "{live}");
            assert_eq!(live["result"]["project"], json!(project));
        }
    }
    let entries = sink.0.lock().unwrap();
    assert_eq!(entries.len(), calls.len());
    let trace = format!("{entries:?}");
    let frames = std::fs::read_to_string(root.path().join("traffic.jsonl")).unwrap();
    let mut replies = 0;
    for line in frames.lines() {
        let frame: Value = serde_json::from_str(line).unwrap();
        if frame["attributes"]["direction"] == "outbound" {
            let result = &frame["attributes"]["body"]["data"]["result"];
            let text = result["content"][0]["text"].as_str().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(text).unwrap(),
                result["structuredContent"]
            );
            assert_eq!(result["structuredContent"]["request_id"], "visible-receipt");
            assert!(!result.to_string().contains("fixture-artist"));
            replies += 1;
        }
    }
    assert_eq!(replies, calls.len());
    for saved in [&trace, &frames] {
        assert!(saved.contains("visible-receipt"));
        assert!(saved.contains("failed"));
    }
    assert_eq!(
        (
            trace.contains("private-launch-project"),
            frames.contains("private-launch-project")
        ),
        (false, false)
    );
}

#[tokio::test]
async fn lifecycle_read_masks_refused_inputs_and_policy_errors() {
    use crate::gateway::middleware::QuotaMiddleware;
    let root = tempfile::tempdir().unwrap();
    let (mut gs, sink) = recording_gateway(root.path());
    let args = json!({"action":"operation","project":"/private-project",
        "dcc_path":r"C:\private-executable","request_id":"query"});
    let refused = call_tool(&gs, "lifecycle_read", args.clone(), "owner").await;
    assert_eq!(refused["structuredContent"]["not_admitted"], true);
    let frames = std::fs::read_to_string(root.path().join("traffic.jsonl")).unwrap();
    assert!(frames.contains("lifecycle_read") && frames.contains(SENSITIVE_INPUT_PLACEHOLDER));
    assert!(!frames.contains("private-"));

    Arc::get_mut(&mut gs.middleware_chain)
        .unwrap()
        .add_before(Arc::new(QuotaMiddleware::new(0)));
    let denied = call_tool(&gs, "lifecycle_read", args, "owner").await;
    assert_eq!(denied["isError"], true);
    let entries = sink.0.lock().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(!format!("{entries:?}").contains("private-"));
    assert_eq!(entries[1].result_preview, SENSITIVE_INPUT_PLACEHOLDER);
    assert_eq!(
        entries[1].output_payload.as_ref().unwrap().content,
        SENSITIVE_INPUT_PLACEHOLDER
    );
}

#[tokio::test]
async fn lifecycle_recording_does_not_restore_or_copy_a_replacement_reply() {
    let root = tempfile::tempdir().unwrap();
    let (mut gs, sink) = recording_gateway(root.path());
    let replacement = r"could not inspect C:\private-replacement\work";
    Arc::get_mut(&mut gs.middleware_chain)
        .unwrap()
        .prepend_after(Arc::new(TransformAfter {
            text: Some(replacement),
            is_error: Some(true),
        }));
    for tool in ["lifecycle", "lifecycle_read"] {
        let req = request(
            "tools/call",
            json!("observe"),
            Some(json!({"name":tool,"arguments":{"action":"active_work"}})),
        );
        let reply = dispatch_single_request(&gs, &req, "session", &HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(reply["result"]["content"][0]["text"], replacement);
        assert!(reply["result"].get("structuredContent").is_none());
    }
    let frames = std::fs::read_to_string(root.path().join("traffic.jsonl")).unwrap();
    assert!(!frames.contains("structuredContent"));
    assert!(!frames.contains("private-replacement"));
    assert!(!format!("{:?}", sink.0.lock().unwrap()).contains("private-replacement"));
}

#[test]
fn lifecycle_recording_masks_paths_in_errors_observations_and_nested_recovery() {
    let windows = r"C:\private-win\project";
    let original = "private-source";
    let canonical = "/resolved/private-target";
    let args = json!({"project": original});
    for reply in [
        json!({"error":format!("could not open {original}"),"not_admitted":true}),
        json!({"software":[{"location":windows,"executable":"private-app"}]}),
        json!({"state":"outcome_unknown","project":canonical,"recovery":{
            "state":"registered","future_detail":format!("at {windows}"),
            "nested":[format!("binding={canonical}"),json!({"plan_path":"private-plan"})]
        },"result":{"message":json!({"scene":windows}).to_string(),
            "unknown_key":original,"binding_key":"private-binding"}}),
    ] {
        let saved = recorded_lifecycle_reply(&args, &reply);
        assert!(!saved.to_string().contains("private-"), "{saved}");
        assert_eq!(saved["state"], reply["state"]);
        assert_eq!(saved["recovery"]["state"], reply["recovery"]["state"]);
        assert!(reply.to_string().contains("private-"));
    }
}

#[tokio::test]
async fn lifecycle_refused_project_path_names_the_input_and_admits_nothing() {
    let root = tempfile::tempdir().unwrap();
    let (gs, sink) = recording_gateway(root.path());
    let capture = root.path().join("traffic.jsonl");
    let file = root.path().join("private-scene.blend");
    std::fs::write(&file, b"scene").unwrap();
    for (project, reason) in [
        (root.path().join("private-missing"), "project_not_found"),
        (file, "project_not_directory"),
    ] {
        let start = request(
            "tools/call",
            json!("start"),
            Some(
                json!({"name":"lifecycle","arguments":{"action":"start","dcc_type":"fixture",
                "project":project,"request_id":"refused"}}),
            ),
        );
        let response = dispatch_single_request(&gs, &start, "session", &HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], true);
        let answer = &response["result"]["structuredContent"];
        assert_eq!(answer["not_admitted"], true);
        assert_eq!(answer["category"], "invalid_input");
        assert_eq!(answer["reason"], reason);
        assert_eq!(
            answer["input"],
            json!({"field":"project","expected":"existing_directory"})
        );
        assert!(
            answer["error"]
                .as_str()
                .unwrap()
                .contains("Nothing was started")
        );

        let query = request(
            "tools/call",
            json!("query"),
            Some(json!({"name":"lifecycle",
                "arguments":{"action":"operation","request_id":"refused"}})),
        );
        let response = dispatch_single_request(&gs, &query, "session", &HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], true, "{response}");
    }
    let entries = sink.0.lock().unwrap();
    assert!(!entries.is_empty());
    assert!(!format!("{entries:?}").contains("private-"));
    let traffic = std::fs::read_to_string(capture).unwrap();
    assert!(traffic.contains("client_to_gateway") && traffic.contains("gateway_to_client"));
    assert!(!traffic.contains("private-"));
}

/// The MCP result of a launch that timed out carries the CLI report's fields.
#[cfg(unix)]
#[tokio::test]
async fn lifecycle_launch_timeout_is_unknown_and_only_suggests_observing() {
    let registry = tempfile::tempdir().unwrap();
    let (gs, sink) = recording_gateway(registry.path());
    let project = tempfile::Builder::new()
        .prefix("private-timeout-")
        .tempdir()
        .unwrap();
    std::fs::create_dir(project.path().join(".meshy-dcc")).unwrap();
    std::fs::write(
        project.path().join(".meshy-dcc/launch-plan.json"),
        json!({"schema_version":1,"dcc_type":"fixture","executable":"/bin/sh",
            "argv":["{executable}","-c","exec sleep 3"]})
        .to_string(),
    )
    .unwrap();
    let start = request(
        "tools/call",
        json!("start"),
        Some(
            json!({"name":"lifecycle","arguments":{"action":"start","dcc_type":"fixture",
            "project":project.path(),"request_id":"slow","timeout_ms":500}}),
        ),
    );
    let accepted = dispatch_single_request(&gs, &start, "session", &HeaderMap::new())
        .await
        .unwrap();
    assert_eq!(accepted["result"]["isError"], false, "{accepted}");
    let query = request(
        "tools/call",
        json!("query"),
        Some(json!({"name":"lifecycle",
            "arguments":{"action":"operation","request_id":"slow"}})),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let operation = loop {
        let response = dispatch_single_request(&gs, &query, "session", &HeaderMap::new())
            .await
            .unwrap();
        let operation = response["result"]["structuredContent"].clone();
        if operation.get("result").is_some() || std::time::Instant::now() >= deadline {
            break operation;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let result = &operation["result"];
    assert_eq!(result["launched"], true, "{operation}");
    for recovery in [&operation["recovery"], &result["recovery"]] {
        assert_eq!(recovery["operation_id"], operation["operation_id"]);
        assert_eq!(recovery["can_close"], false);
    }
    assert!(operation.to_string().contains("private-timeout-"));
    assert!(!format!("{:?}", sink.0.lock().unwrap()).contains("private-timeout-"));
    let traffic = std::fs::read_to_string(registry.path().join("traffic.jsonl")).unwrap();
    assert!(!traffic.contains("private-timeout-"));
    assert_eq!(result["category"], "outcome_unknown");
    assert_eq!(result["reason"], "outcome_unknown");
    assert_eq!(result["retryable"], false);
    assert_eq!(result["next_action"]["id"], "check_running_host");
    // Register after the timeout. This row is observable but cannot serve
    // calls yet. A second row must not appear in an exact instance lookup.
    use meshy_dcc_transport::discovery::types::{ServiceEntry, ServiceStatus};
    let mut entry = ServiceEntry::new("fixture", "127.0.0.1", 18001);
    entry.status = ServiceStatus::Booting;
    let id = entry.instance_id.to_string();
    gs.instance_diagnostics.record_readiness(
        entry.instance_id,
        meshy_dcc_skill_rest::ReadinessReport {
            process: true,
            dcc: true,
            skill_catalog: false,
            dispatcher: true,
            host_execution_bridge: false,
            main_thread_executor: false,
        },
    );
    gs.registry.register(entry).unwrap();
    let action = &result["next_action"];
    let list = read_launch_observation(&gs, action).await;
    assert_eq!(list["instances"][0]["instance_id"], id);
    assert_eq!(list["instances"][0]["status"], "booting");

    let other = ServiceEntry::new("fixture", "127.0.0.1", 18002);
    gs.registry.register(other).unwrap();
    let mut known = json!({"action":"start","result":{
        "instance_id": id,
        "next_action":{"id":"wait_for_instance","command":["meshy-dcc","wait-ready"]}
    }});
    crate::gateway::lifecycle::gateway_start_observation(&mut known);
    let observed = read_launch_observation(&gs, &known["result"]["next_action"]).await;
    assert_eq!(observed["total"], 1);
    assert_eq!(observed["instances"][0]["instance_id"], id);
    let readiness = &observed["instances"][0]["diagnostics"]["readiness"];
    assert_eq!(readiness["skill_catalog"], false);
    assert_eq!(readiness["dispatcher"], true);
    assert!(gs.resolve_instance(&gs.registry, Some(&id), None).is_err());
}

#[cfg(unix)]
async fn read_launch_observation(gs: &GatewayState, action: &Value) -> Value {
    assert!(action.get("command").is_none(), "{action}");
    assert_eq!(action["request"]["method"], "resources/read");
    let read = request(
        "resources/read",
        json!("observe"),
        Some(action["request"]["params"].clone()),
    );
    let response = dispatch_single_request(gs, &read, "session", &HeaderMap::new())
        .await
        .unwrap();
    let text = response["result"]["contents"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn lifecycle_expired_budget_and_read_only_policy_never_dispatch() {
    let mut gs = test_gateway_state();
    let project = tempfile::tempdir().unwrap();
    let params = json!({"name":"lifecycle","arguments":{"action":"start","dcc_type":"fixture",
        "project":project.path(),"request_id":"no-dispatch"},"_meta":{"meshy-dcc/timeout_ms":0}});
    let denied = dispatch_single_request(
        &gs,
        &request("tools/call", json!(1), Some(params.clone())),
        "session",
        &HeaderMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(denied["result"]["isError"], true);
    assert!(
        denied["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("deadline")
    );
    assert!(!gs.registry.registry_dir().join("start-instance").exists());
    gs.policy = Arc::new(GatewayPolicy {
        read_only: true,
        ..Default::default()
    });
    let mut params = params;
    params["_meta"] = json!({});
    let denied = dispatch_single_request(
        &gs,
        &request("tools/call", json!(2), Some(params)),
        "session",
        &HeaderMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(denied["result"]["isError"], true);
    assert!(!gs.registry.registry_dir().join("start-instance").exists());
}

#[tokio::test]
async fn lifecycle_activity_does_not_count_its_own_observation_as_active_work() {
    let gs = test_gateway_state();
    let query = request(
        "tools/call",
        json!("activity"),
        Some(json!({"name":"lifecycle","arguments":{"action":"active_work"}})),
    );
    let response = dispatch_single_request(&gs, &query, "session", &HeaderMap::new())
        .await
        .unwrap();
    assert_eq!(response["result"]["structuredContent"]["state"], "idle");
    assert_eq!(response["result"]["structuredContent"]["pending_calls"], 0);
}

fn state_in(dir: &std::path::Path) -> GatewayState {
    let mut gs = test_gateway_state();
    gs.registry = Arc::new(FileRegistry::new(dir).unwrap());
    gs
}

/// Every path under `root`, with the content of its files.
fn snapshot(root: &std::path::Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(dir) = open.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.insert(path.clone(), Vec::new());
                open.push(path);
            } else {
                found.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    found
}

async fn call_tool(gs: &GatewayState, tool: &str, arguments: Value, session: &str) -> Value {
    let call = request(
        "tools/call",
        json!(1),
        Some(json!({"name":tool,"arguments":arguments,
            "_meta":{"agent_context":{"agent_name":"fixture-client","session_id":session}}})),
    );
    dispatch_single_request(gs, &call, session, &HeaderMap::new())
        .await
        .unwrap()["result"]
        .clone()
}

/// Admit a start through `lifecycle` and wait until nothing writes its record.
async fn settled_start(gs: &GatewayState, project: &std::path::Path) -> Value {
    let start = json!({"action":"start","dcc_type":"fixture","project":project,
        "request_id":"owned-start","timeout_ms":5000});
    let accepted = call_tool(gs, "lifecycle", start, "owner").await;
    assert_eq!(accepted["isError"], false, "{accepted}");
    let settled = call_tool(
        gs,
        "lifecycle_read",
        json!({"action":"wait","request_id":"owned-start","timeout_ms":10_000}),
        "owner",
    )
    .await;
    let state = &settled["structuredContent"]["state"];
    assert!(state != "accepted" && state != "running", "{settled}");
    settled["structuredContent"].clone()
}

#[tokio::test]
async fn lifecycle_read_changes_nothing_for_any_arguments() {
    let registry = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("project.fixture"), "original").unwrap();
    let gs = state_in(registry.path());
    let operation = settled_start(&gs, project.path()).await;
    let handle = &operation["operation_id"];
    let before = (snapshot(registry.path()), snapshot(project.path()));

    let actions = [
        json!("configure_project"),
        json!("start"),
        json!("stop"),
        json!("Start"),
        json!(" start"),
        json!("lifecycle.start"),
        json!("load_skill"),
        json!(""),
        json!(null),
        json!(["wait", "start"]),
        json!({"start": null}),
        json!("software"),
        json!("operation"),
        json!("wait"),
        json!("active_work"),
    ];
    let extras = [
        json!({}),
        json!({"dcc_type":"fixture","project":project.path(),"request_id":"new-start"}),
        json!({"dcc_type":"fixture","project":project.path(),"dcc_path":"/bin/sh","request_id":"new-configure"}),
        json!({"operation_id":handle,"request_id":"new-stop"}),
        json!({"operation_id":handle,"request_id":"new-stop","discard_unsaved":true}),
        json!({"operation_id":handle,"timeout_ms":1}),
        json!({"request_id":"owned-start","timeout_ms":1}),
        json!({"request_id":"never-submitted","timeout_ms":1}),
        json!({"operation_id":"../../escape"}),
        json!({"timeout_ms":0}),
        json!({"agent_name":"fixture-client","session_id":"owner"}),
        json!({"arguments":{"action":"start"}}),
    ];
    let observations = ["software", "operation", "wait", "active_work"];
    for action in &actions {
        for extra in &extras {
            let mut arguments = extra.clone();
            arguments["action"] = action.clone();
            let result = call_tool(&gs, "lifecycle_read", arguments.clone(), "owner").await;
            let observes = action.as_str().is_some_and(|a| observations.contains(&a));
            let smuggles = [
                "dcc_type",
                "project",
                "dcc_path",
                "discard_unsaved",
                "arguments",
            ]
            .iter()
            .any(|key| extra.get(key).is_some());
            if !observes || smuggles {
                assert_eq!(result["isError"], true, "{arguments}: {result}");
                assert_eq!(
                    result["structuredContent"]["not_admitted"], true,
                    "{arguments}: {result}"
                );
            }
            // Compared after each call: a dispatched operation saves its
            // receipt before it is answered.
            let after = (snapshot(registry.path()), snapshot(project.path()));
            assert!(before == after, "state changed by {arguments}: {result}");
        }
    }
    assert!(gs.pending_calls.read().await.is_empty());

    // The arguments refused above are ones `lifecycle` does admit.
    let mut admitted = extras[1].clone();
    admitted["action"] = json!("start");
    let accepted = call_tool(&gs, "lifecycle", admitted, "owner").await;
    assert_eq!(accepted["isError"], false, "{accepted}");
    assert!(before.0 != snapshot(registry.path()));
}

#[tokio::test]
async fn lifecycle_read_recovery_preserves_dead_rows_receipts_and_project() {
    use meshy_dcc_lifecycle::application::instance_launch::LifecycleStore;
    use meshy_dcc_transport::discovery::types::ServiceEntry;

    let registry = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("scene"), b"unsaved work").unwrap();
    let gs = state_in(registry.path());
    let settled = settled_start(&gs, project.path()).await;
    let id = settled["operation_id"].as_str().unwrap();
    // Model an interrupted launch without spawning a process.
    let store = LifecycleStore::new(registry.path());
    let mut launch = store.load(id).unwrap().unwrap();
    launch.launched = true;
    launch.owned = true;
    let managed = launch.management.as_mut().unwrap();
    managed.state = "outcome_unknown".into();
    managed.result = Some(json!({"recovery":{"state":"awaiting_registration"},
        "next_action":{"id":"check_running_host","command":["meshy-dcc","list"]}}));
    store.save(&launch).unwrap();
    // Dropping the writer releases its sentinel. A pruning read would delete this row.
    FileRegistry::new(registry.path())
        .unwrap()
        .register(ServiceEntry::new("fixture", "127.0.0.1", 18001))
        .unwrap();
    assert_eq!(
        FileRegistry::read_snapshot(registry.path())
            .unwrap()
            .dead
            .len(),
        1
    );
    let before = (snapshot(registry.path()), snapshot(project.path()));
    for action in ["operation", "wait"] {
        let args = json!({"action":action,"operation_id":id});
        let read = call_tool(&gs, "lifecycle_read", args.clone(), "owner").await;
        let live = &read["structuredContent"];
        assert_eq!(live["recovery"]["reason"], "pid_not_recorded", "{read}");
        assert_eq!(live["result"]["recovery"]["state"], "awaiting_registration");
        assert_eq!(
            live["result"]["next_action"]["request"]["method"],
            "resources/read"
        );
        assert_eq!(
            before,
            (snapshot(registry.path()), snapshot(project.path()))
        );
        assert_eq!(read, call_tool(&gs, "lifecycle", args, "owner").await);
    }
}

#[tokio::test]
async fn lifecycle_read_shares_ownership_and_results_with_lifecycle() {
    let registry = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let mut gs = state_in(registry.path());
    let handle = settled_start(&gs, project.path()).await["operation_id"].clone();
    // Observing needs no mutation rights.
    gs.policy = Arc::new(GatewayPolicy {
        read_only: true,
        ..Default::default()
    });
    for arguments in [
        json!({"action":"software"}),
        json!({"action":"operation","operation_id":handle}),
        json!({"action":"operation","request_id":"owned-start"}),
        json!({"action":"wait","operation_id":handle}),
        json!({"action":"active_work"}),
        json!({"action":"active_work","session_id":"owner"}),
    ] {
        let read = call_tool(&gs, "lifecycle_read", arguments.clone(), "owner").await;
        let mixed = call_tool(&gs, "lifecycle", arguments.clone(), "owner").await;
        assert_eq!(read, mixed, "{arguments}");
    }
    let owned = json!({"action":"operation","operation_id":handle});
    let read = call_tool(&gs, "lifecycle_read", owned.clone(), "owner").await;
    assert_eq!(read["isError"], false, "{read}");
    for action in ["operation", "wait"] {
        let arguments = json!({"action":action,"operation_id":handle});
        let other = call_tool(&gs, "lifecycle_read", arguments, "another").await;
        assert_eq!(other["isError"], true, "{other}");
        assert!(other["structuredContent"].get("project").is_none());
    }
}

#[tokio::test]
async fn lifecycle_read_honors_the_request_deadline() {
    let registry = tempfile::tempdir().unwrap();
    let gs = state_in(registry.path());
    let expired = request(
        "tools/call",
        json!(1),
        Some(
            json!({"name":"lifecycle_read","arguments":{"action":"active_work"},
            "_meta":{"meshy-dcc/timeout_ms":0}}),
        ),
    );
    let refused = dispatch_single_request(&gs, &expired, "session", &HeaderMap::new())
        .await
        .unwrap();
    assert_eq!(refused["result"]["isError"], true);
    assert!(
        refused["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("deadline")
    );
}

/// Two clients often use the same JSON-RPC ID. The observation must report the
/// other client's call, not itself, and leave that call's record in place.
#[tokio::test]
async fn lifecycle_read_counts_other_calls_but_never_itself() {
    let registry = tempfile::tempdir().unwrap();
    let gs = state_in(registry.path());
    let arguments = json!({"action":"active_work"});
    let idle = call_tool(&gs, "lifecycle_read", arguments.clone(), "session").await;
    assert_eq!(idle["structuredContent"]["state"], "idle", "{idle}");
    assert_eq!(idle["structuredContent"]["pending_calls"], 0);

    gs.pending_calls.write().await.insert(
        "1".into(),
        crate::gateway::state::PendingCall {
            agent_context: None,
            work: true,
            backend_url: String::new(),
            backend_request_id: "1".into(),
        },
    );
    for _ in 0..2 {
        let busy = call_tool(&gs, "lifecycle_read", arguments.clone(), "session").await;
        assert_eq!(busy["structuredContent"]["state"], "busy", "{busy}");
        assert_eq!(busy["structuredContent"]["pending_calls"], 1);
    }
    let pending = gs.pending_calls.read().await;
    assert_eq!(pending.len(), 1);
    assert!(pending["1"].work);
}

#[tokio::test]
async fn lifecycle_instructions_cover_workspace_reuse_live_host_and_code_only_exception() {
    let response = dispatch(&request("initialize", json!("guide"), None)).await;
    let guide = response["result"]["instructions"].as_str().unwrap();
    for phrase in [
        "Blender, Godot, Unity",
        "use the live host through Core",
        "native readback",
        "first inspect the current workspace",
        "only when none exists",
        "target is ambiguous",
        "explicit code-only",
    ] {
        assert!(
            guide.contains(phrase),
            "missing workflow guidance: {phrase}"
        );
    }
}

const TEST_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Y9ZQmcAAAAASUVORK5CYII=";

async fn rich_image_gateway_state() -> (
    GatewayState,
    Arc<CaptureSink>,
    tempfile::TempDir,
    tokio::sync::oneshot::Sender<()>,
    String,
) {
    let app = axum::Router::new()
        .route(
            "/health",
            axum::routing::get(|| async { axum::Json(json!({"ok": true})) }),
        )
        .route(
            "/v1/call",
            axum::routing::post(|headers: axum::http::HeaderMap| async move {
                let request_id = headers
                    .get("x-request-id")
                    .and_then(|value| value.to_str().ok());
                axum::Json(json!({
                    "success": true,
                    "request_id": request_id,
                    "output": {
                        "success": true,
                        "context": {
                            "__rich__": {
                                "kind": "image",
                                "mime": "image/png",
                                "data": TEST_PNG_BASE64
                            }
                        }
                    }
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });

    let registry_dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(FileRegistry::new(registry_dir.path()).unwrap());
    let instance_id = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
    {
        let registry = &registry;
        let mut entry = meshy_dcc_transport::discovery::types::ServiceEntry::new(
            "maya",
            "127.0.0.1",
            backend_port,
        );
        entry.instance_id = instance_id;
        registry.register(entry).unwrap();
    }

    let sink = Arc::new(CaptureSink::default());
    let audit = Arc::new(crate::gateway::middleware::AuditMiddleware::new(
        sink.clone(),
    ));
    let mut gs = test_gateway_state();
    gs.registry = registry;
    gs.middleware_chain = Arc::new(
        crate::gateway::middleware::MiddlewareChain::new()
            .with_before(audit.clone())
            .with_after(audit),
    );

    let tool_slug = format!("maya.{instance_id}.ui_control__snapshot");
    let record = crate::gateway::capability::CapabilityRecord::new(
        tool_slug.clone(),
        "ui_control__snapshot".to_string(),
        "ui_control__snapshot".to_string(),
        Some("ui-control".to_string()),
        "Capture an application screenshot",
        vec![],
        "maya".to_string(),
        instance_id,
        true,
        true,
        None,
    );
    gs.capability_index.upsert_instance(
        instance_id,
        vec![record],
        crate::gateway::capability::InstanceFingerprint(1),
    );

    tokio::time::sleep(Duration::from_millis(25)).await;
    (gs, sink, registry_dir, shutdown_tx, tool_slug)
}

fn decode_toon_result(result: &Value) -> Value {
    let text = result["text"].as_str().expect("compact result has text");
    toon_format::decode_default(text).expect("compact result is valid TOON")
}

#[tokio::test]
async fn initialize_advertises_mcp_compact_response_capability() {
    let req = request(
        "initialize",
        json!(1),
        Some(json!({"protocolVersion": "2025-03-26"})),
    );
    let response = dispatch(&req).await;

    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(
        response["result"]["capabilities"]["experimental"]["meshy-dcc"]["compactResponses"]["formats"]
            [1],
        "toon"
    );
    assert!(
        response["result"].get("text").is_none(),
        "initialize must remain legacy JSON so clients can negotiate capabilities"
    );
}

#[tokio::test]
async fn tools_list_legacy_response_stays_json() {
    let req = request("tools/list", json!(2), None);
    let response = dispatch(&req).await;

    let tools = response["result"]["tools"]
        .as_array()
        .expect("legacy tools/list returns tools array");
    assert_eq!(tools.len(), 6, "gateway tools/list must stay bounded");
    assert!(response["result"].get("text").is_none());
}

#[tokio::test]
async fn tools_list_can_return_json_rpc_safe_compact_toon() {
    let req = request(
        "tools/list",
        json!("compact-list"),
        Some(json!({"_meta": {"response_format": "toon"}})),
    );
    let response = dispatch(&req).await;

    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["id"], "compact-list");
    assert_eq!(response["result"]["response_format"], "toon");
    assert_eq!(response["result"]["mimeType"], TOON_MIME);
    assert_eq!(
        response["result"]["_meta"]["token_accounting"]["response_format"],
        "toon"
    );

    let decoded = decode_toon_result(&response["result"]);
    let tools = decoded["tools"]
        .as_array()
        .expect("compact tools/list decodes to tools array");
    assert_eq!(
        tools.len(),
        6,
        "compact mode must not fan out backend tools"
    );
}

#[tokio::test]
async fn explicit_mcp_json_opt_out_wins_over_compact_alias() {
    let req = request(
        "tools/list",
        json!("json-opt-out"),
        Some(json!({"_meta": {"response_format": "json", "compact": true}})),
    );
    let response = dispatch(&req).await;

    let tools = response["result"]["tools"]
        .as_array()
        .expect("explicit JSON opt-out keeps the legacy tools/list shape");
    assert_eq!(tools.len(), 6);
    assert!(response["result"].get("text").is_none());
    assert!(response["result"].get("response_format").is_none());
}

#[tokio::test]
async fn batch_request_compacts_only_opted_in_items() {
    let gs = test_gateway_state();
    let batch = vec![
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {"_meta": {"compact": true}}
        }),
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
    ];

    let response = handle_batch_request(&gs, "test-session", &batch, &HeaderMap::new()).await;
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("batch response body");
    let body: Value = serde_json::from_slice(&bytes).expect("JSON-RPC batch body");
    let items = body.as_array().expect("batch response is array");

    assert_eq!(items[0]["result"]["response_format"], "toon");
    assert_eq!(items[1]["result"], json!({}));
    assert!(items[1]["result"].get("text").is_none());
}

#[tokio::test]
async fn resources_read_compact_preserves_content_hints_inside_toon() {
    let req = request(
        "resources/read",
        json!("docs"),
        Some(json!({
            "uri": "gateway://docs/agent-workflows",
            "_meta": {"response_format": "toon"}
        })),
    );
    let response = dispatch(&req).await;

    assert_eq!(response["result"]["response_format"], "toon");
    let decoded = decode_toon_result(&response["result"]);
    assert_eq!(
        decoded["contents"][0]["uri"],
        "gateway://docs/agent-workflows"
    );
    assert_eq!(decoded["contents"][0]["mimeType"], "application/json");
    assert!(decoded["contents"][0]["text"].as_str().is_some());
}

#[tokio::test]
async fn tools_call_search_compact_preserves_call_tool_result_shape() {
    let req = request(
        "tools/call",
        json!(3),
        Some(json!({
            "name": "search",
            "arguments": {"kind": "tool", "query": "sphere"},
            "_meta": {"responseFormat": "toon"}
        })),
    );
    let response = dispatch(&req).await;

    assert_eq!(response["result"]["isError"], false);
    assert_eq!(response["result"]["content"][0]["type"], "text");
    assert_eq!(response["result"]["content"][0]["mimeType"], TOON_MIME);
    assert_eq!(
        response["result"]["_meta"]["token_accounting"]["response_format"],
        "toon"
    );
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("compact tool content has text");
    let decoded: Value = toon_format::decode_default(text).expect("tool content is TOON");
    assert_eq!(decoded["total"], 0);
    assert!(decoded["hits"].as_array().is_some());
}

#[tokio::test]
async fn tools_call_search_records_meta_and_server_network_attribution() {
    let gs = test_gateway_state();
    let mut headers = HeaderMap::new();
    headers.insert(
        crate::gateway::caller_attribution::INTERNAL_SOURCE_IP_HEADER,
        "192.0.2.44".parse().unwrap(),
    );
    let req = request(
        "tools/call",
        json!("attributed-search"),
        Some(json!({
            "name": "search",
            "arguments": {"kind": "tool", "query": "sphere"},
            "_meta": {
                "agent_context": {
                    "actor_id": "artist-1",
                    "client_platform": "cursor",
                    "sourceIp": "203.0.113.100"
                }
            }
        })),
    );

    let response = dispatch_single_request(&gs, &req, "test-session", &headers)
        .await
        .expect("request has id");

    assert_eq!(response["result"]["isError"], false);
    let telemetry = gs.search_telemetry.snapshot(10);
    let agent = telemetry.recent[0]
        .agent_context
        .as_ref()
        .expect("MCP search should keep attribution");
    assert_eq!(agent.actor_id.as_deref(), Some("artist-1"));
    assert_eq!(agent.client_platform.as_deref(), Some("cursor"));
    assert_eq!(agent.source_ip.as_deref(), Some("192.0.2.44"));
}

#[tokio::test]
async fn gateway_call_routes_emit_native_image_without_audit_base64() {
    let (gs, sink, _registry_dir, _shutdown, tool_slug) = rich_image_gateway_state().await;

    for (index, route) in ["call", "call_tool"].into_iter().enumerate() {
        let req = request(
            "tools/call",
            json!(format!("rich-image-{index}")),
            Some(json!({
                "name": route,
                "arguments": {
                    "tool_slug": tool_slug,
                    "arguments": {}
                }
            })),
        );
        let response = dispatch_single_request(&gs, &req, "test-session", &HeaderMap::new())
            .await
            .expect("request has id");

        assert_eq!(response["result"]["isError"], false);
        let content = response["result"]["content"]
            .as_array()
            .expect("tools/call content array");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image", "route {route}");
        assert_eq!(content[1]["mimeType"], "image/png", "route {route}");
        assert_eq!(content[1]["data"], TEST_PNG_BASE64, "route {route}");

        let safe_text = content[0]["text"].as_str().expect("text content");
        assert!(
            !safe_text.contains(TEST_PNG_BASE64),
            "route {route} must remove image base64 from text"
        );
        let safe_payload: Value = serde_json::from_str(safe_text).expect("sanitized backend JSON");
        assert_eq!(
            safe_payload
                .pointer("/output/context/__rich__/data")
                .and_then(Value::as_str),
            Some(NATIVE_IMAGE_PLACEHOLDER),
            "route {route} keeps an explicit native-content placeholder"
        );
    }

    let entries = sink.0.lock().unwrap();
    assert_eq!(entries.len(), 2);
    for entry in entries.iter() {
        assert!(!entry.result_preview.contains(TEST_PNG_BASE64));
        assert!(
            !entry
                .output_payload
                .as_ref()
                .expect("captured output payload")
                .content
                .contains(TEST_PNG_BASE64)
        );
    }
}

#[tokio::test]
async fn after_call_transform_drops_preextracted_native_image() {
    let (mut gs, _sink, _registry_dir, _shutdown, tool_slug) = rich_image_gateway_state().await;

    for (index, middleware, expected_text, expected_error) in [
        (
            0,
            TransformAfter {
                text: Some("filtered by policy"),
                is_error: None,
            },
            Some("filtered by policy"),
            false,
        ),
        (
            1,
            TransformAfter {
                text: None,
                is_error: Some(true),
            },
            None,
            true,
        ),
    ] {
        gs.middleware_chain = Arc::new(
            crate::gateway::middleware::MiddlewareChain::new().with_after(Arc::new(middleware)),
        );
        let req = request(
            "tools/call",
            json!(format!("rich-image-transform-{index}")),
            Some(json!({
                "name": "call",
                "arguments": {"tool_slug": tool_slug, "arguments": {}}
            })),
        );

        let response = dispatch_single_request(&gs, &req, "test-session", &HeaderMap::new())
            .await
            .expect("request has id");
        let content = response["result"]["content"].as_array().unwrap();
        assert_eq!(
            content.len(),
            1,
            "middleware must re-approve native content"
        );
        assert_eq!(response["result"]["isError"], expected_error);
        if let Some(expected_text) = expected_text {
            assert_eq!(content[0]["text"], expected_text);
        }
    }
}

#[tokio::test]
async fn after_call_rejection_drops_preextracted_native_image() {
    let (mut gs, _sink, _registry_dir, _shutdown, tool_slug) = rich_image_gateway_state().await;
    gs.middleware_chain = Arc::new(
        crate::gateway::middleware::MiddlewareChain::new().with_after(Arc::new(RejectAfter)),
    );
    let req = request(
        "tools/call",
        json!("rich-image-rejected"),
        Some(json!({
            "name": "call",
            "arguments": {"tool_slug": tool_slug, "arguments": {}}
        })),
    );

    let response = dispatch_single_request(&gs, &req, "test-session", &HeaderMap::new())
        .await
        .expect("request has id");
    let content = response["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(response["result"]["isError"], true);
    assert!(
        content[0]["text"]
            .as_str()
            .unwrap()
            .contains("image blocked")
    );
    assert!(
        !serde_json::to_string(content)
            .unwrap()
            .contains(TEST_PNG_BASE64)
    );
}

#[test]
fn malformed_rich_image_is_redacted_without_native_content() {
    let raw = json!({
        "output": {
            "context": {
                "__rich__": {
                    "kind": "image",
                    "mime": "image/png",
                    "data": "not valid base64"
                }
            }
        }
    })
    .to_string();

    let (safe_text, images) = extract_native_rich_images(raw);

    assert!(images.is_empty());
    assert!(!safe_text.contains("not valid base64"));
    let safe: Value = serde_json::from_str(&safe_text).unwrap();
    assert_eq!(
        safe.pointer("/output/context/__rich__/data")
            .and_then(Value::as_str),
        Some(INVALID_IMAGE_PLACEHOLDER)
    );
    assert_eq!(
        safe.pointer("/output/context/__rich__/native_image_error")
            .and_then(Value::as_str),
        Some("invalid base64 image data")
    );
}

#[test]
fn image_typed_tool_data_outside_content_blocks_is_left_alone() {
    let raw = json!({
        "content": [{"type": "text", "text": "graph"}],
        "structuredContent": {
            "nodes": [{"name": "Base", "type": "image", "parameters": {"image": "a.png"}}]
        }
    })
    .to_string();

    let (safe_text, images) = extract_native_rich_images(raw.clone());

    assert!(images.is_empty());
    assert_eq!(safe_text, raw);
}

#[test]
fn sidecar_native_mcp_image_is_promoted_without_base64_in_outer_text() {
    let raw = json!({
        "content": [
            {"type": "text", "text": "captured"},
            {"type": "image", "mimeType": "image/png", "data": TEST_PNG_BASE64}
        ],
        "isError": false
    })
    .to_string();

    let (safe_text, images) = extract_native_rich_images(raw);

    assert_eq!(images.len(), 1);
    assert_eq!(images[0]["type"], "image");
    assert_eq!(images[0]["mimeType"], "image/png");
    assert_eq!(images[0]["data"], TEST_PNG_BASE64);
    assert!(!safe_text.contains(TEST_PNG_BASE64));
    let safe: Value = serde_json::from_str(&safe_text).unwrap();
    assert_eq!(safe["content"][1]["data"], NATIVE_IMAGE_PLACEHOLDER);
}

#[tokio::test]
async fn mcp_audit_deeply_redacts_ui_text_and_credentials_without_metadata() {
    let sink = Arc::new(CaptureSink::default());
    let audit = Arc::new(crate::gateway::middleware::AuditMiddleware::new(
        sink.clone(),
    ));
    let mut gs = test_gateway_state();
    gs.middleware_chain = Arc::new(
        crate::gateway::middleware::MiddlewareChain::new()
            .with_before(audit.clone())
            .with_after(audit),
    );
    let req = request(
        "tools/call",
        json!("sensitive-input"),
        Some(json!({
            "name": "call",
            "arguments": {
                "tool_slug": "maya.missing.ui_control__act",
                "arguments": {
                    "action": "set_text",
                    "text": "private typed value",
                    "password": "password-value",
                    "access_token": "token-value"
                }
            }
        })),
    );

    let response = dispatch_single_request(&gs, &req, "session", &HeaderMap::new())
        .await
        .unwrap();
    let encoded_response = serde_json::to_string(&response).unwrap();
    let entries = sink.0.lock().unwrap();
    let input = &entries[0].input_payload.as_ref().unwrap().content;

    for secret in ["private typed value", "password-value", "token-value"] {
        assert!(!input.contains(secret));
        assert!(!encoded_response.contains(secret));
    }
    assert!(input.contains("[REDACTED_SENSITIVE_INPUT]"));
}

#[cfg(feature = "admin")]
#[tokio::test]
async fn initialize_client_info_flows_to_mcp_call_admin_stats() {
    let trace_log = Arc::new(crate::gateway::admin::TraceLog::new(10));
    let audit_log: Arc<crate::gateway::admin::AuditLog> =
        Arc::new(parking_lot::Mutex::new(Vec::new()));
    let sink = Arc::new(
        crate::gateway::admin::AdminAuditSink::new(audit_log, 10).with_trace_log(trace_log.clone()),
    );
    let audit = Arc::new(crate::gateway::middleware::AuditMiddleware::new(sink));
    let mut gs = test_gateway_state();
    gs.middleware_chain = Arc::new(
        crate::gateway::middleware::MiddlewareChain::new()
            .with_before(audit.clone())
            .with_after(audit),
    );
    let init = request(
        "initialize",
        json!("init"),
        Some(json!({
            "protocolVersion": "2025-03-26",
            "clientInfo": {"name": "Codex Desktop", "version": "1.2.3"}
        })),
    );
    let init_response = dispatch_single_request(&gs, &init, "client-session-a", &HeaderMap::new())
        .await
        .expect("initialize request has id");
    assert_eq!(
        init_response["result"]["serverInfo"]["name"],
        "test-gateway"
    );

    let call = request(
        "tools/call",
        json!("client-call"),
        Some(json!({
            "name": "search",
            "arguments": {"kind": "tool", "query": "sphere"}
        })),
    );
    let call_response = dispatch_single_request(&gs, &call, "client-session-a", &HeaderMap::new())
        .await
        .expect("call request has id");
    assert_eq!(call_response["result"]["isError"], false);

    let traces = trace_log.recent(10);
    assert_eq!(traces.len(), 1);
    let agent = traces[0]
        .agent_context
        .as_ref()
        .expect("MCP call should inherit initialize client attribution");
    assert_eq!(agent.agent_name.as_deref(), Some("Codex Desktop"));
    assert_eq!(agent.agent_version.as_deref(), Some("1.2.3"));
    assert_eq!(agent.agent_kind.as_deref(), Some("mcp-client"));
    assert_eq!(agent.client_platform.as_deref(), Some("Codex Desktop"));

    let stats = crate::gateway::admin::StatsAggregator::new(trace_log)
        .compute(crate::gateway::admin::StatsRange::All);
    assert_eq!(stats.top_agents[0].name, "Codex Desktop@1.2.3");
    assert_eq!(stats.top_client_platforms[0].name, "Codex Desktop");
}

#[tokio::test]
async fn tools_call_audit_records_compact_token_accounting() {
    let sink = Arc::new(CaptureSink::default());
    let audit_middleware = Arc::new(crate::gateway::middleware::AuditMiddleware::new(
        sink.clone(),
    ));
    let mut gs = test_gateway_state();
    gs.middleware_chain = Arc::new(
        crate::gateway::middleware::MiddlewareChain::new()
            .with_before(audit_middleware.clone())
            .with_after(audit_middleware),
    );
    let req = request(
        "tools/call",
        json!("compact-audit"),
        Some(json!({
            "name": "call",
            "arguments": {
                "tool_slug": "maya.abcdef01.render",
                "arguments": {}
            },
            "_meta": {"response_format": "toon"}
        })),
    );

    let response = dispatch_single_request(&gs, &req, "test-session", &HeaderMap::new())
        .await
        .expect("request has id");

    assert_eq!(
        response["result"]["_meta"]["token_accounting"]["response_format"],
        "toon"
    );
    let entries = sink.0.lock().unwrap();
    let tokens = entries[0]
        .token_accounting
        .as_ref()
        .expect("MCP audit should capture compact token accounting");
    assert_eq!(tokens.response_format, "toon");
    assert_eq!(tokens.token_estimator, "meshy-dcc-byte4-v1");
    assert!(tokens.original_tokens >= tokens.returned_tokens);
}

#[tokio::test]
async fn tools_call_compact_preserves_text_error_payloads() {
    let req = request(
        "tools/call",
        json!("describe-error"),
        Some(json!({
            "name": "describe",
            "arguments": {},
            "_meta": {"response_format": "toon"}
        })),
    );
    let response = dispatch(&req).await;

    assert_eq!(response["result"]["isError"], true);
    assert_eq!(response["result"]["content"][0]["mimeType"], TOON_MIME);
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("compact tool error has text");
    let decoded: Value = toon_format::decode_default(text).expect("tool error is TOON");
    assert!(
        decoded["text"]
            .as_str()
            .is_some_and(|message| message.contains("describe requires")),
        "compact error should preserve original message, got {decoded}"
    );
}

#[tokio::test]
async fn compact_tools_call_keeps_json_rpc_errors_unchanged() {
    let req = request(
        "tools/call",
        json!(4),
        Some(json!({
            "name": "search",
            "arguments": [1, 2, 3],
            "_meta": {"response_format": "toon"}
        })),
    );
    let response = dispatch(&req).await;

    assert_eq!(
        response["error"]["code"],
        meshy_dcc_jsonrpc::error_codes::INVALID_PARAMS
    );
    assert!(response.get("result").is_none());
    assert!(response["error"].get("_meta").is_none());
}

// ── kind=all compact tests (PIP-2454 regression) ──────────────────

#[test]
fn compact_kind_all_preserves_tools_and_skills_subtrees() {
    // Simulate a kind=all response payload (as produced by tools.rs
    // after compact_tools_hits + compact_skills_list).
    // The compact_tool_text_payload must detect the kind=all shape
    // and preserve both tools and skills subtrees instead of
    // falling through to legacy_payload.clone().
    let payload = json!({
        "search_id": "search-001",
        "ranker_version": "v2.1.0",
        "index_generation": "gen-001",
        "tools": {
            "total": 2,
            "hits": [
                {"tool_slug": "blender.abc.create_cube", "backend_tool": "create_cube", "dcc_type": "blender", "score": 98, "loaded": true},
                {"tool_slug": "blender.abc.render", "backend_tool": "render", "dcc_type": "blender", "score": 85, "loaded": true}
            ],
            "capped": false
        },
        "skills": {
            "skills": [
                {"tool_slug": "blender.abc.blender-export", "skill_name": "blender-export", "dcc_type": "blender", "score": 90},
                {"tool_slug": "blender.abc.blender-import", "skill_name": "blender-import", "dcc_type": "blender", "score": 80}
            ],
            "total": 2,
            "capped": false
        }
    });

    let compact = compact_tool_text_payload(Some("search"), &payload);

    // Must have both tools and skills keys (not just tools alone)
    assert!(
        compact.get("tools").is_some(),
        "kind=all compact must keep tools"
    );
    assert!(
        compact.get("skills").is_some(),
        "kind=all compact must keep skills"
    );

    // Must strip the raw text metadata fields that are only
    // part of the legacy full response
    let compact_str = serde_json::to_string(&compact).unwrap();
    assert!(
        compact_str.len() < 2000,
        "kind=all compact payload must be well under 10K chars (got {} chars)",
        compact_str.len()
    );
}

#[test]
fn compact_kind_all_strips_extra_metadata_keys() {
    // kind=all response may carry extra keys from the internal
    // response serialization. compact must only keep the five
    // canonical keys.
    let payload = json!({
        "search_id": "search-001",
        "ranker_version": "v2.1.0",
        "index_generation": "gen-001",
        "tools": {"total": 0, "hits": []},
        "skills": {"skills": [], "total": 0},
        "internal_scratch": "should-be-dropped",
        "raw_jsonrpc": "should-be-dropped",
    });

    let compact = compact_tool_text_payload(Some("search"), &payload);

    assert_eq!(compact.as_object().unwrap().len(), 5);
    assert!(compact.get("internal_scratch").is_none());
    assert!(compact.get("raw_jsonrpc").is_none());
    assert!(compact.get("search_id").is_some());
    assert!(compact.get("tools").is_some());
    assert!(compact.get("skills").is_some());
}

#[test]
fn compact_single_kind_hits_still_works() {
    // Regression: single-kind (hits-based) compact path must
    // not be broken by the kind=all addition.
    let payload = json!({
        "total": 3,
        "hits": [
            {"tool_slug": "maya.abc.sphere", "backend_tool": "sphere", "callable_id": "sphere", "dcc_type": "maya", "score": 99, "tags": ["modeling"], "loaded": true},
            {"tool_slug": "maya.abc.cube", "backend_tool": "cube", "callable_id": "cube", "dcc_type": "maya", "score": 80, "tags": [], "loaded": true},
            {"tool_slug": "maya.abc.render", "backend_tool": "render", "callable_id": "render", "dcc_type": "maya", "score": 60, "tags": [], "loaded": true}
        ]
    });

    let compact = compact_tool_text_payload(Some("search"), &payload);

    assert_eq!(compact["total"], 3);
    assert_eq!(compact["hits"].as_array().unwrap().len(), 3);
    // compact_search_payload strips redundant callable_id
    // (callable_id == backend_tool, so it's omitted)
    assert!(compact["hits"][0].get("callable_id").is_none());
    // but preserves tool_slug
    assert_eq!(compact["hits"][0]["tool_slug"], "maya.abc.sphere");
}
