//! What the CLI says about the Meshy account and about failed cloud calls,
//! against a stand-in for Meshy's Hosted MCP on loopback. Every run gets its
//! own HOME and data dir and a made-up credential.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

const EMAIL: &str = "artist@example.com";
const STATUS: [&str; 2] = ["auth", "status"];
const VERIFY: [&str; 3] = ["auth", "status", "--verify"];

/// What the stand-in answers to a call of the named tool.
type Answer = fn(&str) -> Response;

/// Serve `answer` for every tool call until the test process ends, and return
/// the MCP URL.
fn hosted_mcp(answer: Answer) -> String {
    let app = Router::new().route(
        "/mcp",
        post(move |Json(body): Json<Value>| async move {
            answer(body["params"]["name"].as_str().unwrap())
        }),
    );
    format!("{}/mcp", serve(app))
}

/// Serve `answer` for every renewal of a sign-in, and return the issuer.
fn issuer(answer: fn() -> Response) -> String {
    serve(Router::new().route(
        "/openapi/oauth/token",
        post(move || async move { answer() }),
    ))
}

/// Serve `app` until the test process ends, and return its URL.
fn serve(app: Router) -> String {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                sender.send(listener.local_addr().unwrap()).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
    });
    format!("http://{}", receiver.recv().unwrap())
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
    cli_command(home, mcp_url, api_key, args).output().unwrap()
}

fn cli_command(home: &Path, mcp_url: &str, api_key: Option<&str>, args: &[&str]) -> Command {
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
        .args(args);
    command
}

/// A sign-in stored under `home` that expires far in the future.
fn sign_in(home: &Path, mcp_url: &str) {
    store_sign_in(
        home,
        json!({
            "region": "global",
            "issuer": "http://127.0.0.1:9",
            "mcp_resource": mcp_url,
            "client_id": "meshy-dcc",
            "access_token": "token",
            "expires_at": 4_000_000_000_u64,
            "updated_at": 0,
        }),
    );
}

/// A sign-in stored under `home` whose access token has expired and that
/// `issuer` can renew. Returns the file it is stored in.
fn expired_sign_in(home: &Path, mcp_url: &str, issuer: &str) -> PathBuf {
    store_sign_in(
        home,
        json!({
            "region": "global",
            "issuer": issuer,
            "mcp_resource": mcp_url,
            "client_id": "meshy-dcc",
            "access_token": "expired",
            "refresh_token": "refresh",
            "expires_at": 1_000,
            "generation": 1,
            "updated_at": 0,
        }),
    )
}

fn store_sign_in(home: &Path, credentials: Value) -> PathBuf {
    let store = meshy_dcc_cloud::TokenStore::new(home.join("data"));
    store
        .save(&serde_json::from_value(credentials).unwrap())
        .unwrap();
    store.auth_path()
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

/// Scripts read the status, so it must not wait for Meshy or change the
/// sign-in: also one that a call would renew first.
#[test]
fn auth_status_asks_nobody_by_default() {
    static REQUESTS: AtomicUsize = AtomicUsize::new(0);
    fn count() -> Response {
        REQUESTS.fetch_add(1, Ordering::SeqCst);
        StatusCode::SERVICE_UNAVAILABLE.into_response()
    }
    let home = tempfile::tempdir().unwrap();
    let mcp_url = hosted_mcp(|_| count());
    let auth_file = expired_sign_in(home.path(), &mcp_url, &issuer(count));
    let before = std::fs::read(&auth_file).unwrap();

    let stored = status(&cli(home.path(), &mcp_url, None, &STATUS));
    assert_eq!(stored["signed_in"], true);
    assert_eq!(stored["expired"], true);
    assert_eq!(stored["source"], "o_auth_store");
    let key = status(&cli(home.path(), &mcp_url, Some("msy_dummy"), &STATUS));
    assert_eq!(key["source"], "env_api_key");
    for status in [&stored, &key] {
        assert_eq!(status.get("account"), None);
        assert_eq!(status.get("account_error"), None);
        let hint = status["account_hint"].as_str().unwrap();
        assert!(hint.contains("meshy-dcc auth status --verify"), "{hint}");
    }
    assert_eq!(REQUESTS.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&auth_file).unwrap(), before);

    // Nobody is signed in, so there is no account to look up.
    let empty = tempfile::tempdir().unwrap();
    let signed_out = status(&cli(empty.path(), &mcp_url, None, &STATUS));
    assert_eq!(signed_out["signed_in"], false);
    assert_eq!(signed_out.get("account_hint"), None);
}

#[test]
fn auth_status_verify_names_the_account_and_its_plan() {
    let home = tempfile::tempdir().unwrap();
    let mcp_url = hosted_mcp(account);
    sign_in(home.path(), &mcp_url);
    let signed_in = status(&cli(home.path(), &mcp_url, None, &VERIFY));
    assert_eq!(signed_in["signed_in"], true);
    assert_eq!(signed_in["region"], "global");
    assert_eq!(
        signed_in["account"],
        json!({"email": EMAIL, "plan": "pro"}),
        "{signed_in}"
    );
    assert_eq!(signed_in.get("account_error"), None);
    assert_eq!(signed_in.get("account_hint"), None);

    let key = status(&cli(home.path(), &mcp_url, Some("msy_dummy"), &VERIFY));
    assert_eq!(key["source"], "env_api_key");
    assert_eq!(key["account"]["email"], EMAIL);
    assert!(!key.to_string().contains("msy_dummy"));
}

#[test]
fn auth_status_verify_says_when_the_account_has_no_email() {
    let home = tempfile::tempdir().unwrap();
    let mcp_url = hosted_mcp(|_| result(json!({"structuredContent": {"tier": "free"}})));
    let output = cli(home.path(), &mcp_url, Some("msy_dummy"), &VERIFY);
    assert_eq!(
        status(&output)["account"],
        json!({"email": null, "plan": "free"})
    );
}

#[test]
fn auth_status_verify_renews_an_expired_sign_in() {
    let home = tempfile::tempdir().unwrap();
    let mcp_url = hosted_mcp(account);
    let issuer = issuer(|| {
        Json(json!({"access_token": "renewed", "token_type": "Bearer", "expires_in": 3600}))
            .into_response()
    });
    expired_sign_in(home.path(), &mcp_url, &issuer);
    let renewed = status(&cli(home.path(), &mcp_url, None, &VERIFY));
    assert_eq!(renewed["signed_in"], true);
    assert_eq!(renewed["expired"], false, "{renewed}");
    assert!(renewed["expires_at"].as_u64().unwrap() > 1_000, "{renewed}");
    assert_eq!(renewed["account"]["email"], EMAIL);
}

/// A failure recorded with the sign-in makes the web page ask for a new one,
/// so looking at the status while Meshy cannot be reached records none.
#[test]
fn auth_status_verify_leaves_a_sign_in_it_cannot_renew_as_it_was() {
    let home = tempfile::tempdir().unwrap();
    let mcp_url = hosted_mcp(account);
    // Nothing listens there.
    let auth_file = expired_sign_in(home.path(), &mcp_url, "http://127.0.0.1:9");
    let before = std::fs::read(&auth_file).unwrap();
    let offline = status(&cli(home.path(), &mcp_url, None, &VERIFY));
    assert_eq!(offline["signed_in"], true);
    assert_eq!(offline["expired"], true);
    assert_eq!(offline.get("account"), None);
    assert_eq!(offline["account_error"]["code"], "MESHY_UNAVAILABLE");
    assert_eq!(std::fs::read(&auth_file).unwrap(), before);
}

#[test]
fn auth_status_verify_says_when_meshy_no_longer_accepts_the_sign_in() {
    let home = tempfile::tempdir().unwrap();
    let mcp_url = hosted_mcp(account);
    let issuer = issuer(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response()
    });
    expired_sign_in(home.path(), &mcp_url, &issuer);
    let refused = status(&cli(home.path(), &mcp_url, None, &VERIFY));
    assert_eq!(refused["signed_in"], false);
    assert_eq!(refused["reauth_required"], true);
    assert_eq!(refused.get("account"), None);
    assert_eq!(refused["account_error"]["code"], "NOT_SIGNED_IN");
}

/// The rest of the status is on this computer, so it is shown without Meshy.
#[test]
fn auth_status_verify_works_when_the_account_cannot_be_read() {
    let home = tempfile::tempdir().unwrap();
    // Nothing listens there.
    let unreachable = "http://127.0.0.1:9/mcp";
    let signed_out = status(&cli(home.path(), unreachable, None, &VERIFY));
    assert_eq!(signed_out["signed_in"], false);
    assert_eq!(signed_out.get("account"), None);
    assert_eq!(signed_out.get("account_error"), None);

    sign_in(home.path(), unreachable);
    let offline = status(&cli(home.path(), unreachable, None, &VERIFY));
    assert_eq!(offline["signed_in"], true);
    assert_eq!(offline.get("account"), None);
    assert_eq!(offline["account_error"]["code"], "MESHY_UNAVAILABLE");

    let refusing = hosted_mcp(|_| StatusCode::UNAUTHORIZED.into_response());
    let refused = status(&cli(home.path(), &refusing, Some("msy_dummy"), &VERIFY));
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

/// An API key does not say which Meshy site it belongs to, so the user can,
/// as for an import.
#[test]
fn auth_status_verify_asks_the_named_region() {
    let home = tempfile::tempdir().unwrap();
    let mcp_url = hosted_mcp(account);
    let verify_cn = ["auth", "status", "--verify", "--region", "cn"];
    let output = cli_command(home.path(), &mcp_url, Some("msy_dummy"), &verify_cn)
        .env_remove("MESHY_DCC_MCP_URL")
        // Nothing gets out: the error names the site that was asked.
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("https_proxy", "http://127.0.0.1:9")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .unwrap();
    let message = status(&output)["account_error"]["message"].to_string();
    assert!(message.contains("mcp.meshy.cn"), "{message}");

    // Without `--verify` no site is asked.
    let args = ["auth", "status", "--region", "cn"];
    let output = cli(home.path(), &mcp_url, None, &args);
    assert_eq!(output.status.code(), Some(2));
}

/// A server may repeat the credential it was sent.
#[test]
fn a_failed_cloud_call_never_prints_the_credential() {
    let mcp_url = format!(
        "{}/mcp",
        serve(Router::new().route(
            "/mcp",
            post(|headers: HeaderMap| async move {
                let sent = headers["authorization"].to_str().unwrap().to_string();
                (StatusCode::FORBIDDEN, sent)
            }),
        ))
    );
    let issuer = serve(Router::new().route(
        "/openapi/oauth/token",
        post(|body: String| async move { (StatusCode::SERVICE_UNAVAILABLE, body) }),
    ));
    let home = tempfile::tempdir().unwrap();
    store_sign_in(
        home.path(),
        json!({
            "region": "global",
            "issuer": issuer,
            "mcp_resource": mcp_url,
            "client_id": "meshy-dcc",
            "access_token": "secret-access",
            "refresh_token": "secret-refresh",
            "expires_at": 1_000,
            "generation": 1,
            "updated_at": 0,
        }),
    );
    let assets = ["assets", "list"];
    for (key, args) in [
        (None, &VERIFY[..]),
        (None, &assets[..]),
        (Some("msy_secret"), &VERIFY[..]),
        (Some("msy_secret"), &assets[..]),
    ] {
        let output = cli(home.path(), &mcp_url, key, args);
        let printed = [output.stdout, output.stderr].concat();
        let printed = String::from_utf8_lossy(&printed);
        assert!(printed.contains("[REDACTED]"), "{printed}");
        assert!(!printed.contains("secret"), "{printed}");
    }
}

/// The email is for the user who asked: no file, usage count or bug report
/// gets it.
#[test]
fn the_email_is_only_printed() {
    let home = tempfile::tempdir().unwrap();
    let mcp_url = hosted_mcp(account);
    sign_in(home.path(), &mcp_url);
    let run = |args: &[&str]| {
        cli_command(home.path(), &mcp_url, None, args)
            // Debug builds count nothing unless asked.
            .env("MESHY_DCC_TELEMETRY", "1")
            .env("MESHY_DCC_TELEMETRY_HOST", "http://127.0.0.1:9")
            .env_remove("CI")
            .env_remove("GITHUB_ACTIONS")
            .output()
            .unwrap()
    };
    let output = run(&VERIFY);
    assert!(String::from_utf8_lossy(&output.stdout).contains(EMAIL));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(EMAIL));

    let report = status(&run(&["report", "--summary", "The import stopped"]));
    assert!(!report.to_string().contains(EMAIL), "{report}");

    let mut dirs = vec![home.path().to_path_buf()];
    let mut files = 0;
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                files += 1;
                let content = std::fs::read(&path).unwrap();
                assert!(
                    !String::from_utf8_lossy(&content).contains(EMAIL),
                    "{}",
                    path.display()
                );
            }
        }
    }
    assert!(files > 1, "the runs wrote more than the sign-in");
}
