//! What the CLI says about the Meshy account and about failed cloud calls,
//! against a stand-in for Meshy's Hosted MCP on loopback. Every run gets its
//! own HOME and data dir and a made-up credential.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::mpsc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

const EMAIL: &str = "artist@example.com";

/// What the stand-in answers to a call of the named tool.
type Answer = fn(&str) -> Response;

/// Serve `answer` for every tool call until the test process ends, and return
/// the MCP URL.
fn hosted_mcp(answer: Answer) -> String {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let app = Router::new().route(
                    "/mcp",
                    post(move |Json(body): Json<Value>| async move {
                        answer(body["params"]["name"].as_str().unwrap())
                    }),
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                sender.send(listener.local_addr().unwrap()).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
    });
    format!("http://{}/mcp", receiver.recv().unwrap())
}

fn result(result: Value) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": "1", "result": result})).into_response()
}

fn tool_error(text: &str) -> Response {
    result(json!({"isError": true, "content": [{"type": "text", "text": text}]}))
}

fn account(tool: &str) -> Response {
    assert_eq!(tool, "get_account");
    result(json!({"structuredContent": {"email": EMAIL, "tier": "pro", "entitlements": {}}}))
}

fn cli(home: &Path, mcp_url: &str, api_key: Option<&str>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_meshy-dcc"));
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env(
            "MESHY_DCC_SETTINGS_FILE",
            home.join(".meshy-dcc/settings.json"),
        )
        .env("MESHY_DCC_DATA_DIR", home.join("data"))
        .env("MESHY_DCC_REGISTRY_DIR", home.join("registry"))
        .env("MESHY_DCC_GATEWAY_PORT", "19799")
        .env("MESHY_DCC_INSTALL_OFFLINE", "true")
        .env("MESHY_DCC_TELEMETRY", "0")
        .env("MESHY_DCC_MCP_URL", mcp_url)
        .env("MESHY_DCC_OAUTH_ISSUER", "http://127.0.0.1:9")
        .env_remove("MESHY_API_KEY");
    if let Some(key) = api_key {
        command.env("MESHY_API_KEY", key);
    }
    command
        .args(["--no-auto-gateway", "--output", "json"])
        .args(args)
        .output()
        .unwrap()
}

/// A sign-in stored under `home` that expires far in the future.
fn sign_in(home: &Path, mcp_url: &str) {
    let store = meshy_dcc_cloud::TokenStore::new(home.join("data"));
    let credentials = json!({
        "region": "global",
        "issuer": "http://127.0.0.1:9",
        "mcp_resource": mcp_url,
        "client_id": "meshy-dcc",
        "access_token": "token",
        "expires_at": 4_000_000_000_u64,
        "updated_at": 0,
    });
    store
        .save(&serde_json::from_value(credentials).unwrap())
        .unwrap();
}

fn status(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn error(output: &Output) -> Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr
        .lines()
        .find(|line| line.starts_with("{\"error\""))
        .unwrap_or_else(|| panic!("no error envelope: {stderr}"));
    serde_json::from_str::<Value>(line).unwrap()["error"].clone()
}

#[test]
fn auth_status_names_the_account_and_its_plan() {
    let home = tempfile::tempdir().unwrap();
    let mcp_url = hosted_mcp(account);
    sign_in(home.path(), &mcp_url);
    let signed_in = status(&cli(home.path(), &mcp_url, None, &["auth", "status"]));
    assert_eq!(signed_in["signed_in"], true);
    assert_eq!(signed_in["region"], "global");
    assert_eq!(
        signed_in["account"],
        json!({"email": EMAIL, "plan": "pro"}),
        "{signed_in}"
    );
    assert_eq!(signed_in.get("account_error"), None);

    let key = status(&cli(
        home.path(),
        &mcp_url,
        Some("msy_dummy"),
        &["auth", "status"],
    ));
    assert_eq!(key["source"], "env_api_key");
    assert_eq!(key["account"]["email"], EMAIL);
    assert!(!key.to_string().contains("msy_dummy"));
}

/// The rest of the status is on this computer, so it is shown without Meshy.
#[test]
fn auth_status_works_when_the_account_cannot_be_read() {
    let home = tempfile::tempdir().unwrap();
    // Nothing listens there.
    let unreachable = "http://127.0.0.1:9/mcp";
    let signed_out = status(&cli(home.path(), unreachable, None, &["auth", "status"]));
    assert_eq!(signed_out["signed_in"], false);
    assert_eq!(signed_out.get("account"), None);
    assert_eq!(signed_out.get("account_error"), None);

    sign_in(home.path(), unreachable);
    let offline = status(&cli(home.path(), unreachable, None, &["auth", "status"]));
    assert_eq!(offline["signed_in"], true);
    assert_eq!(offline.get("account"), None);
    assert_eq!(offline["account_error"]["code"], "MESHY_UNAVAILABLE");

    let refusing = hosted_mcp(|_| StatusCode::UNAUTHORIZED.into_response());
    let refused = status(&cli(
        home.path(),
        &refusing,
        Some("msy_dummy"),
        &["auth", "status"],
    ));
    assert_eq!(refused["account_error"]["code"], "NOT_SIGNED_IN");
}

#[test]
fn failed_cloud_calls_have_their_own_codes_and_exit_1() {
    let home = tempfile::tempdir().unwrap();
    let args = ["assets", "list", "--kind", "models"];
    let output = cli(home.path(), "http://127.0.0.1:9/mcp", None, &args);
    assert_eq!(output.status.code(), Some(1));
    let not_signed_in = error(&output);
    assert_eq!(not_signed_in["code"], "NOT_SIGNED_IN");
    assert!(
        not_signed_in["message"]
            .as_str()
            .unwrap()
            .contains("meshy-dcc auth login")
    );

    let answers: [(Answer, &str, bool); 4] = [
        (
            |_| tool_error("scope_not_granted: this API key lacks the permissions"),
            "ACCESS_DENIED",
            false,
        ),
        (
            |_| StatusCode::FORBIDDEN.into_response(),
            "ACCESS_DENIED",
            false,
        ),
        (
            |_| StatusCode::TOO_MANY_REQUESTS.into_response(),
            "RATE_LIMITED",
            true,
        ),
        (
            |_| StatusCode::SERVICE_UNAVAILABLE.into_response(),
            "MESHY_UNAVAILABLE",
            true,
        ),
    ];
    for (answer, code, retryable) in answers {
        let output = cli(home.path(), &hosted_mcp(answer), Some("msy_dummy"), &args);
        assert_eq!(output.status.code(), Some(1), "{code}");
        let error = error(&output);
        assert_eq!(error["code"], code, "{error}");
        assert_eq!(error["exit_code"], 1);
        assert_eq!(error["retryable"], retryable, "{error}");
    }
}
