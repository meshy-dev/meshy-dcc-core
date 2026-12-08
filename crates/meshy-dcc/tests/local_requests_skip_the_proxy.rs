//! Requests to this computer never go through a proxy, even with
//! `HTTP_PROXY` and `HTTPS_PROXY` set and no `NO_PROXY`: the CLI's check that
//! the gateway runs (`handle-url` makes it first), and the gateway's calls and
//! health probes to a DCC instance. A gateway on another machine is still
//! reached through the proxy. A test binary of its own, as it sets those
//! variables.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Request, State};
use axum::routing::{get, post};
use meshy_dcc::application::gateway_ensure::{EnsureGatewayArgs, ensure_gateway_running};
use meshy_dcc_gateway::gateway::{GatewayConfig, GatewayRunner};
use meshy_dcc_transport::discovery::types::ServiceEntry;
use serde_json::{Value, json};

type Seen = Arc<Mutex<Vec<String>>>;

/// Answer every request with 502, keeping each request line.
fn serve_proxy(listener: TcpListener) -> Seen {
    let seen = Seen::default();
    let record = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut head = [0_u8; 2048];
            let read = stream.read(&mut head).unwrap_or(0);
            let line = String::from_utf8_lossy(&head[..read])
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            record.lock().unwrap().push(line);
            let _ = stream.write_all(
                b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            );
        }
    });
    seen
}

/// A DCC instance on this computer, counting the requests per path.
async fn serve_instance() -> (u16, Arc<Mutex<HashMap<String, usize>>>) {
    let hits = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let ready = || async { Json(json!({"process": true, "dispatcher": true, "dcc": true})) };
    let app = axum::Router::new()
        .route("/v1/readyz", get(ready))
        .route("/health", get(ready))
        .route("/healthz", get(ready))
        .route(
            "/mcp",
            post(|Json(request): Json<Value>| async move {
                Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": {"pong": true}}))
            }),
        )
        .layer(axum::middleware::from_fn_with_state(
            hits.clone(),
            |State(hits): State<Arc<Mutex<HashMap<String, usize>>>>,
             request: Request,
             next: axum::middleware::Next| async move {
                *hits
                    .lock()
                    .unwrap()
                    .entry(request.uri().path().to_string())
                    .or_default() += 1;
                next.run(request).await
            },
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, hits)
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn requests_to_this_computer_skip_the_proxy() {
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    // SAFETY: the only test in this binary, before it starts other threads.
    unsafe {
        for key in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            std::env::set_var(key, &proxy_url);
        }
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("no_proxy");
        std::env::set_var("MESHY_DCC_TELEMETRY", "0");
    }
    let seen = serve_proxy(proxy);

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let registry_dir = dir.path().join("registry");
            let (instance_port, instance_hits) = serve_instance().await;
            let gateway_port = free_port();
            let runner = GatewayRunner::new(GatewayConfig {
                gateway_port,
                registry_dir: Some(registry_dir.clone()),
                admin_enabled: false,
                update_manifest_url: None,
                health_check_interval_secs: 1,
                ..GatewayConfig::default()
            })
            .unwrap();
            let outcome = runner.run_election().await.unwrap();
            assert!(outcome.is_gateway);

            // What `handle-url` does first: find the gateway running. A
            // gateway it does not see would be started from this file, which
            // is not a program.
            let not_a_gateway = dir.path().join("meshy-dcc-server");
            std::fs::write(&not_a_gateway, b"").unwrap();
            let ensured = ensure_gateway_running(&EnsureGatewayArgs {
                host: "127.0.0.1".to_string(),
                port: gateway_port,
                name: None,
                registry_dir,
                remote_host: "127.0.0.1".to_string(),
                remote_port: 0,
                gateway_idle_timeout_secs: 30,
                gateway_bin: Some(not_a_gateway),
                wait_timeout_secs: 2,
                allow_staged_restart: false,
                pidfile: None,
            })
            .await
            .unwrap();
            assert!(ensured.already_running);

            // The gateway calls the instance and probes its health.
            let entry = ServiceEntry::new("blender", "127.0.0.1", instance_port);
            let instance_id = entry.instance_id;
            runner.registry.register_async(entry).await.unwrap();
            let answer = meshy_dcc_gateway_ensure::local_client()
                .post(format!("http://127.0.0.1:{gateway_port}/mcp/{instance_id}"))
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(answer.contains(r#""pong":true"#), "{answer}");
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let probed = {
                    let hits = instance_hits.lock().unwrap();
                    ["/v1/readyz", "/health", "/healthz"]
                        .iter()
                        .any(|path| hits.get(*path).is_some_and(|n| *n > 0))
                };
                if probed {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the gateway never probed the instance"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }

            // A gateway profile on another machine still goes through the proxy.
            let remote = "http://gateway.example.invalid/v1/readyz";
            let refused = meshy_dcc_lifecycle::infra::http::HttpGateway::default()
                .get_json(remote)
                .await;
            assert!(
                matches!(refused, Err(meshy_dcc_lifecycle::infra::http::HttpError::Status { status, .. }) if status == 502),
                "{refused:?}"
            );
            assert!(
                seen.lock().unwrap().contains(&format!("GET {remote} HTTP/1.1")),
                "the remote gateway was not reached through the proxy"
            );

            let local: Vec<String> = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|line| {
                    ["127.0.0.1", "localhost", "[::1]"]
                        .iter()
                        .any(|host| line.contains(host))
                })
                .cloned()
                .collect();
            assert!(
                local.is_empty(),
                "requests to this computer went to the proxy: {local:?}"
            );

            for task in [outcome.gateway_abort, outcome.challenger_abort]
                .into_iter()
                .flatten()
            {
                task.abort();
            }
        });
}
