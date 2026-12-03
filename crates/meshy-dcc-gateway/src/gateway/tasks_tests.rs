//! Shutdown tests for the gateway supervisor: a stopping gateway drains
//! in-flight requests for a bounded window, and every shutdown path stops the
//! HTTP listeners.

use super::idle_timeout::DRAIN_GRACE;
use super::*;
use axum::Json;
use axum::routing::{get, post};
use serde_json::json;
use tokio::sync::Notify;

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn gateway_config(dir: &std::path::Path, port: u16) -> GatewayConfig {
    GatewayConfig {
        host: "127.0.0.1".to_string(),
        gateway_port: port,
        heartbeat_secs: 0,
        registry_dir: Some(dir.to_path_buf()),
        admin_enabled: false,
        ..GatewayConfig::default()
    }
}

/// Start a gateway configured as the standalone daemon is, idle timer
/// included.
async fn start_gateway(dir: &std::path::Path) -> (GatewayRunner, ElectionOutcome, u16) {
    let port = free_port();
    let runner = GatewayRunner::new(GatewayConfig {
        adapter_dcc: Some(STANDALONE_GATEWAY_DCC.to_string()),
        ..gateway_config(dir, port)
    })
    .unwrap();
    let outcome = runner.run_election().await.unwrap();
    assert!(outcome.is_gateway, "a free port must win the election");
    (runner, outcome, port)
}

/// A host whose MCP endpoint answers the test's `ping` `delay` after it
/// arrives. The returned `Notify` fires once the host has the ping. Other
/// requests, such as the gateway's own `tools/list`, are answered at once.
async fn spawn_slow_host(delay: Duration) -> (u16, Arc<Notify>) {
    let received = Arc::new(Notify::new());
    let notify = received.clone();
    let app = axum::Router::new()
        .route(
            "/v1/readyz",
            get(|| async { Json(json!({"process": true, "dispatcher": true, "dcc": true})) }),
        )
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .route(
            "/mcp",
            post(move |Json(request): Json<serde_json::Value>| {
                let notify = notify.clone();
                async move {
                    if request["method"] != "ping" {
                        return Json(
                            json!({"jsonrpc": "2.0", "id": request["id"], "result": {"tools": []}}),
                        );
                    }
                    notify.notify_one();
                    tokio::time::sleep(delay).await;
                    Json(json!({"jsonrpc": "2.0", "id": 1, "result": {"done": true}}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, received)
}

/// Send an MCP call for the host registered as `instance_id` through the
/// gateway and return the response body.
async fn call_through_gateway(port: u16, instance_id: uuid::Uuid) -> reqwest::Result<String> {
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp/{instance_id}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
        .send()
        .await?
        .text()
        .await
}

/// Whether `stream` ends (EOF or a connection error) within `within`.
async fn stream_ends(stream: &mut reqwest::Response, within: Duration) -> bool {
    tokio::time::timeout(within, async {
        while let Ok(Some(_)) = stream.chunk().await {}
    })
    .await
    .is_ok()
}

/// Ask the gateway to step down the way a newer gateway does.
async fn request_yield(port: u16) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/gateway/yield"))
        .json(&json!({"challenger_version": "999.0.0", "reason": "test"}))
        .send()
        .await
        .expect("the yield request must get an answer")
}

async fn open_event_stream(port: u16) -> reqwest::Response {
    let stream = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/mcp"))
        .header("accept", "text/event-stream")
        .send()
        .await
        .expect("GET /mcp must open an event stream");
    assert!(stream.status().is_success());
    stream
}

async fn accepts_connections(port: u16) -> bool {
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_ok()
}

async fn wait_until_closed(port: u16, within: Duration) {
    let deadline = tokio::time::Instant::now() + within;
    while accepts_connections(port).await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "gateway port {port} still accepts connections after {within:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A request accepted before the gateway steps down still gets its answer,
/// and the gateway stays up until it has, so a gateway process that exits
/// when its supervisor ends does not cut the response off.
#[tokio::test]
async fn yield_waits_for_an_in_flight_call_to_finish() {
    let dir = tempfile::tempdir().unwrap();
    let (runner, mut outcome, port) = start_gateway(dir.path()).await;
    let (host_port, received) = spawn_slow_host(Duration::from_millis(1500)).await;
    let host = ServiceEntry::new("blender", "127.0.0.1", host_port);
    let instance_id = host.instance_id;
    runner.registry.register_async(host).await.unwrap();

    let call = tokio::spawn(call_through_gateway(port, instance_id));
    received.notified().await;

    assert!(request_yield(port).await.status().is_success());
    let supervisor = outcome.gateway_supervisor.take().unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !supervisor.is_finished(),
        "the gateway must stay up while a call is in flight"
    );
    assert!(
        !accepts_connections(port).await,
        "a stepping-down gateway must stop accepting at once"
    );

    let body = call
        .await
        .unwrap()
        .expect("the in-flight call must complete");
    assert!(body.contains(r#""done":true"#), "unexpected body: {body}");
    tokio::time::timeout(DRAIN_GRACE, supervisor)
        .await
        .expect("the gateway must stop once the call is answered")
        .unwrap();
}

/// A challenger gives up on a yield after 2 s and then keeps the resident.
/// The gateway answers at once, even while another process holds the
/// registry lock that the handoff announcement writes through, and stops.
#[tokio::test]
async fn yield_is_answered_while_the_registry_is_locked() {
    let dir = tempfile::tempdir().unwrap();
    let (_runner, mut outcome, port) = start_gateway(dir.path()).await;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.path().join("services.lock"))
        .unwrap();
    lock.lock().unwrap();

    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap()
        .post(format!("http://127.0.0.1:{port}/gateway/yield"))
        .json(&json!({"challenger_version": "999.0.0", "reason": "test"}))
        .send()
        .await
        .expect("the yield must be answered without waiting for the registry");
    assert!(response.status().is_success());
    let supervisor = outcome.gateway_supervisor.take().unwrap();
    tokio::time::timeout(DRAIN_GRACE + Duration::from_secs(3), supervisor)
        .await
        .expect("the gateway must stop after accepting the yield")
        .unwrap();
    lock.unlock().unwrap();
}

/// Stopping the gateway role, as `gateway stop` and `gateway restart` do to
/// the daemon, answers a call already in flight before the process exits.
/// The gateway runs on a runtime of its own that is dropped once
/// `stop_gateway` returns, as the daemon process exits then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_gateway_answers_an_in_flight_call_before_exit() {
    let dir = tempfile::tempdir().unwrap();
    let registry_dir = dir.path().to_path_buf();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let gateway = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let (runner, mut outcome, port) = start_gateway(&registry_dir).await;
            let _ = started_tx.send((runner.registry.clone(), port));
            let _ = stop_rx.await;
            outcome.stop_gateway().await;
        });
    });

    let (registry, port) = started_rx.await.expect("the gateway must start");
    let (host_port, received) = spawn_slow_host(Duration::from_millis(1500)).await;
    let host = ServiceEntry::new("blender", "127.0.0.1", host_port);
    let instance_id = host.instance_id;
    registry.register_async(host).await.unwrap();
    let call = tokio::spawn(call_through_gateway(port, instance_id));
    received.notified().await;

    let _ = stop_tx.send(());
    let body = call
        .await
        .unwrap()
        .expect("the in-flight call must be answered before the gateway exits");
    assert!(body.contains(r#""done":true"#), "unexpected body: {body}");
    tokio::task::spawn_blocking(move || gateway.join())
        .await
        .unwrap()
        .expect("the gateway thread must exit cleanly");
    assert!(!accepts_connections(port).await);
}

/// A connection that never finishes (an open event stream) holds shutdown
/// for the drain window at most; then it is closed, although the runtime and
/// the client are still there.
#[tokio::test]
async fn drain_window_bounds_a_connection_that_never_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (_runner, mut outcome, port) = start_gateway(dir.path()).await;
    let mut stream = open_event_stream(port).await;

    assert!(request_yield(port).await.status().is_success());
    let supervisor = outcome.gateway_supervisor.take().unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !supervisor.is_finished(),
        "the gateway must give open connections the drain window"
    );

    tokio::time::timeout(DRAIN_GRACE + Duration::from_secs(2), supervisor)
        .await
        .expect("the drain window must bound shutdown")
        .unwrap();
    assert!(!accepts_connections(port).await);
    assert!(
        stream_ends(&mut stream, Duration::from_secs(1)).await,
        "the event stream must be closed once the drain window ends"
    );
}

/// A gateway that stays in its process after a yield (one embedded in a
/// host) closes the connections it still holds, so a successor can bind the
/// port exclusively while the old runtime and the client are still there.
#[tokio::test]
async fn a_gateway_that_yields_in_process_frees_its_port() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let runner = GatewayRunner::new(gateway_config(dir.path(), port)).unwrap();
    let mut outcome = runner.run_election().await.unwrap();
    assert!(outcome.is_gateway, "a free port must win the election");
    let mut stream = open_event_stream(port).await;

    // The yield a newer gateway asks for, without an HTTP request of its own
    // whose server-side close would hold the port in TIME_WAIT.
    let _ = outcome.gateway_yield.as_ref().unwrap().send(true);
    let supervisor = outcome.gateway_supervisor.take().unwrap();
    tokio::time::timeout(DRAIN_GRACE + Duration::from_secs(3), supervisor)
        .await
        .expect("the drain window must bound shutdown")
        .unwrap();
    assert!(
        stream_ends(&mut stream, Duration::from_secs(1)).await,
        "the event stream must be closed once the drain window ends"
    );

    let successor = GatewayRunner::new(gateway_config(dir.path(), port)).unwrap();
    let mut next = successor.run_election().await.unwrap();
    assert!(next.is_gateway, "a successor must bind the freed port");
    next.stop_gateway().await;
    if let Some(challenger) = next.challenger_abort.take() {
        challenger.abort();
    }
}

/// Dropping the handle is a hard stop: the listeners go at once, and so do
/// the connections a drain would wait for.
#[tokio::test]
async fn dropping_the_gateway_handle_stops_the_listeners() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let runner = GatewayRunner::new(gateway_config(dir.path(), port)).unwrap();
    let entry = ServiceEntry::new("blender", "127.0.0.1", free_port());
    let handle = runner.start(entry, None).await.unwrap();
    assert!(handle.is_gateway, "a free port must win the election");
    let mut stream = open_event_stream(port).await;

    drop(handle);
    wait_until_closed(port, Duration::from_secs(1)).await;
    assert!(
        stream_ends(&mut stream, Duration::from_secs(1)).await,
        "the event stream must be closed with the handle"
    );
}

/// The remote listener and its connections go with the handle too, not
/// only the local ones.
#[tokio::test]
async fn dropping_the_gateway_handle_stops_the_remote_listener() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let remote_port = free_port();
    let runner = GatewayRunner::new(GatewayConfig {
        remote_host: Some("127.0.0.1".to_string()),
        remote_gateway_port: remote_port,
        ..gateway_config(dir.path(), port)
    })
    .unwrap();
    let entry = ServiceEntry::new("blender", "127.0.0.1", free_port());
    let handle = runner.start(entry, None).await.unwrap();
    assert!(handle.is_gateway, "a free port must win the election");
    let mut stream = open_event_stream(remote_port).await;

    drop(handle);
    wait_until_closed(port, Duration::from_secs(1)).await;
    wait_until_closed(remote_port, Duration::from_secs(1)).await;
    assert!(
        stream_ends(&mut stream, Duration::from_secs(1)).await,
        "the remote event stream must be closed with the handle"
    );
}

/// A host that took the gateway port over as a challenger stops serving it
/// when the challenger is aborted, as `GatewayHandle` does on drop.
#[tokio::test]
async fn aborting_a_promoted_challenger_stops_the_listeners() {
    let dir = tempfile::tempdir().unwrap();
    // Holds the port but never answers, so the election starts a challenger.
    let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = holder.local_addr().unwrap().port();
    let runner = GatewayRunner::new(GatewayConfig {
        challenger_poll_interval_secs: 1,
        challenger_timeout_secs: 30,
        ..gateway_config(dir.path(), port)
    })
    .unwrap();
    let outcome = runner.run_election().await.unwrap();
    assert!(!outcome.is_gateway);
    let challenger = outcome.challenger_abort.expect("a challenger must start");

    drop(holder);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(response) = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await
            && response.status().is_success()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the challenger did not take the port over"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let stream = open_event_stream(port).await;

    challenger.abort();
    wait_until_closed(port, Duration::from_secs(1)).await;
    drop(stream);
}
