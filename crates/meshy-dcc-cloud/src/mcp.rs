//! Stateless Hosted MCP client speaking JSON-RPC 2.0 over Streamable HTTP JSON.
//!
//! Handles transparent single-flight OAuth refresh + single retry on HTTP 401.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::CloudError;
use crate::oauth::{AuthManager, redirect_refused};
use crate::token_store::{CredentialSource, ResolvedCredential};

/// The values Hosted MCP `list_tasks` takes as `filter`. They group models;
/// pictures take only `all`, and there is no text search.
const ASSET_FILTERS: [&str; 4] = ["all", "untextured", "textured", "animation"];

/// The [`CloudError::McpRpc`] code of a tool that answered with an error, as
/// against a JSON-RPC error of the server.
pub const TOOL_ERROR_CODE: i64 = -32001;

/// Result of Hosted MCP `download_model`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadModelResult {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub raw: Value,
}

/// The Meshy account a credential belongs to, as Hosted MCP `get_account`
/// names it.
///
/// The custom [`fmt::Debug`] implementation redacts the email, so it never
/// reaches a log.
#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct MeshyAccount {
    /// `None`, and `null` in JSON, when Meshy gives no email.
    pub email: Option<String>,
    /// The account's plan, such as `free`, `pro` or `studio`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

impl fmt::Debug for MeshyAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeshyAccount")
            .field("email", &self.email.as_ref().map(|_| "[REDACTED]"))
            .field("plan", &self.plan)
            .finish()
    }
}

/// Stateless JSON-RPC 2.0 client for Meshy's Hosted MCP endpoint.
#[derive(Debug, Clone)]
pub struct HostedMcpClient {
    auth: Arc<AuthManager>,
    mcp_url: String,
    session: Option<String>,
    call_timeout: Option<Duration>,
}

impl HostedMcpClient {
    /// Construct a Hosted MCP client targeting `auth.profile().mcp_resource`.
    #[must_use]
    pub fn new(auth: Arc<AuthManager>) -> Self {
        let mcp_url = auth.profile().mcp_resource.clone();
        Self::with_url(auth, mcp_url)
    }

    /// Construct a Hosted MCP client targeting an explicit MCP URL.
    #[must_use]
    pub fn with_url(auth: Arc<AuthManager>, mcp_url: impl Into<String>) -> Self {
        Self {
            auth,
            mcp_url: mcp_url.into(),
            session: None,
            call_timeout: None,
        }
    }

    /// Give each tool request at most `timeout`. Renewing the sign-in keeps
    /// its own limit: cut short, it could lose the renewed tokens.
    #[must_use]
    pub fn with_call_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = Some(timeout);
        self
    }

    /// Make calls only as the sign-in or API key `session` names
    /// ([`AuthStatus::session`](crate::AuthStatus::session)): once another one
    /// took its place, they fail with [`CloudError::AccountChanged`] before
    /// anything is sent. `None` calls as whoever is signed in.
    #[must_use]
    pub fn for_session(mut self, session: Option<String>) -> Self {
        self.session = session;
        self
    }

    fn check_session(&self, credential: &ResolvedCredential) -> Result<(), CloudError> {
        match &self.session {
            Some(session) if *session != credential.session => Err(CloudError::AccountChanged),
            _ => Ok(()),
        }
    }

    #[must_use]
    pub fn mcp_url(&self) -> &str {
        &self.mcp_url
    }

    /// List tasks on the user's Meshy account via Hosted MCP `list_tasks`.
    /// A `filter` the tool would refuse fails here with
    /// [`CloudError::InvalidAssetFilter`], before any request.
    pub async fn list_tasks(
        &self,
        kind: Option<&str>,
        filter: Option<&str>,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<Value, CloudError> {
        let mut args = Map::new();
        if let Some(kind) = kind.filter(|v| !v.trim().is_empty()) {
            args.insert("kind".to_string(), Value::String(kind.to_string()));
        }
        if let Some(filter) = filter.filter(|v| !v.trim().is_empty()) {
            if !ASSET_FILTERS.contains(&filter) {
                return Err(CloudError::InvalidAssetFilter(format!(
                    "unknown filter '{filter}'; use one of: {}",
                    ASSET_FILTERS.join(", ")
                )));
            }
            if kind == Some("images") && filter != "all" {
                return Err(CloudError::InvalidAssetFilter(format!(
                    "only models can be filtered by '{filter}', not images"
                )));
            }
            args.insert("filter".to_string(), Value::String(filter.to_string()));
        }
        if let Some(page) = page {
            args.insert("page".to_string(), json!(page));
        }
        if let Some(page_size) = page_size {
            args.insert("page_size".to_string(), json!(page_size));
        }
        self.call_tool("list_tasks", Value::Object(args)).await
    }

    /// Fetch details for a single task via Hosted MCP `get_task`.
    pub async fn get_task(&self, task_id: &str) -> Result<Value, CloudError> {
        self.call_tool("get_task", json!({ "task_id": task_id }))
            .await
    }

    /// Request a signed CDN download URL for a task via Hosted MCP `download_model`.
    pub async fn download_model(
        &self,
        task_id: &str,
        format: &str,
        consumer: Option<&str>,
        no_zip: Option<bool>,
    ) -> Result<DownloadModelResult, CloudError> {
        let mut args = Map::new();
        args.insert("task_id".to_string(), Value::String(task_id.to_string()));
        args.insert("format".to_string(), Value::String(format.to_string()));
        if let Some(consumer) = consumer.filter(|v| !v.trim().is_empty()) {
            args.insert("consumer".to_string(), Value::String(consumer.to_string()));
        }
        if let Some(no_zip) = no_zip {
            args.insert("no_zip".to_string(), Value::Bool(no_zip));
        }

        let payload = self
            .call_tool("download_model", Value::Object(args))
            .await?;
        let url = extract_download_url(&payload).ok_or_else(|| CloudError::InvalidResponse {
            endpoint: self.mcp_url.clone(),
            message: "download_model response did not contain a download URL".to_string(),
        })?;

        Ok(DownloadModelResult {
            url,
            format: Some(format.to_string()),
            task_id: Some(task_id.to_string()),
            raw: payload,
        })
    }

    /// Whose account the calls are made as, via Hosted MCP `get_account`.
    pub async fn get_account(&self) -> Result<MeshyAccount, CloudError> {
        let answer = self.call_tool("get_account", json!({})).await?;
        let text = |key: &str| {
            answer
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        let account = MeshyAccount {
            email: text("email"),
            plan: text("tier"),
        };
        if account.email.is_none() && account.plan.is_none() {
            return Err(CloudError::InvalidResponse {
                endpoint: self.mcp_url.clone(),
                message: "get_account response did not name an account".to_string(),
            });
        }
        Ok(account)
    }

    /// Fetch current credit balance via Hosted MCP `get_balance`.
    pub async fn get_balance(&self) -> Result<Value, CloudError> {
        self.call_tool("get_balance", json!({})).await
    }

    /// Invoke a Hosted MCP tool via stateless JSON-RPC 2.0 `tools/call`.
    ///
    /// On HTTP `401`, performs one single-flight refresh (when backed by OAuth
    /// credentials) and retries the request once.
    pub async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<Value, CloudError> {
        let mut credential = self.auth.resolve_bearer_token().await?;
        self.check_session(&credential)?;
        let mut retried_after_401 = false;

        loop {
            let rpc_body = json!({
                "jsonrpc": "2.0",
                "id": uuid::Uuid::new_v4().to_string(),
                "method": "tools/call",
                "params": {
                    "name": tool_name,
                    "arguments": arguments,
                }
            });

            let mut request = self
                .auth
                .http()
                .post(&self.mcp_url)
                .bearer_auth(&credential.bearer_token)
                .header("content-type", "application/json")
                // Streamable HTTP (MCP 2025-03-26): a server may answer a
                // POST with JSON or with an SSE stream, and may refuse a
                // client that does not accept both.
                .header("accept", "application/json, text/event-stream")
                .json(&rpc_body);
            if let Some(timeout) = self.call_timeout {
                request = request.timeout(timeout);
            }
            let resp = request.send().await?;

            let status = resp.status();
            if status.is_redirection() {
                return Err(redirect_refused(&self.mcp_url, status));
            }
            let www_auth = resp
                .headers()
                .get(http::header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);

            if status == http::StatusCode::UNAUTHORIZED
                && !retried_after_401
                && credential.source == CredentialSource::OAuthStore
                && should_refresh_on_401(www_auth.as_deref())
            {
                retried_after_401 = true;
                let refreshed = self
                    .auth
                    .refresh_single_flight(credential.generation, Some(&credential.bearer_token))
                    .await?;
                credential = ResolvedCredential::from_stored(refreshed);
                self.check_session(&credential)?;
                continue;
            }

            let is_event_stream = resp
                .headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    v.trim()
                        .to_ascii_lowercase()
                        .starts_with("text/event-stream")
                });
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                let text = crate::without_secrets(&text, [credential.bearer_token.as_str()]);
                return Err(CloudError::HttpStatus {
                    endpoint: self.mcp_url.clone(),
                    status: status.as_u16(),
                    message: text.chars().take(240).collect(),
                    retry_after: None,
                });
            }

            let rpc_resp: Value = if is_event_stream {
                rpc_response_from_stream(resp, &self.mcp_url)
                    .await?
                    .ok_or_else(|| CloudError::InvalidResponse {
                        endpoint: self.mcp_url.clone(),
                        message: "the event stream carried no JSON-RPC response".to_string(),
                    })?
            } else {
                let text = resp.text().await?;
                serde_json::from_str(&text).map_err(|err| CloudError::InvalidResponse {
                    endpoint: self.mcp_url.clone(),
                    message: err.to_string(),
                })?
            };

            if let Some(error) = rpc_resp.get("error").filter(|v| !v.is_null()) {
                let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Hosted MCP JSON-RPC error");
                let message = crate::without_secrets(message, [credential.bearer_token.as_str()]);
                return Err(CloudError::McpRpc { code, message });
            }

            let result = rpc_resp.get("result").cloned().unwrap_or(Value::Null);
            return unwrap_tool_result(result).map_err(|err| match err {
                CloudError::McpRpc { code, message } => CloudError::McpRpc {
                    code,
                    message: crate::without_secrets(&message, [credential.bearer_token.as_str()]),
                },
                other => other,
            });
        }
    }
}

/// The longest event-stream line read before giving up.
const MAX_EVENT_LINE: usize = 16 * 1024 * 1024;

/// The JSON-RPC response in a server-sent event stream, read as it arrives:
/// the first event whose data is a JSON object carrying `result` or `error`
/// (earlier events may be notifications). The server may keep the stream
/// open after answering, so reading stops at the answer.
async fn rpc_response_from_stream(
    mut resp: reqwest::Response,
    endpoint: &str,
) -> Result<Option<Value>, CloudError> {
    let mut events = EventStream::default();
    let mut pending: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        pending.extend_from_slice(&chunk);
        while let Some(end) = pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            if let Some(response) = events.line(&String::from_utf8_lossy(&line)) {
                return Ok(Some(response));
            }
        }
        if pending.len() > MAX_EVENT_LINE {
            return Err(CloudError::InvalidResponse {
                endpoint: endpoint.to_string(),
                message: "an event stream line is too long".to_string(),
            });
        }
    }
    let last = events.line(&String::from_utf8_lossy(&pending));
    Ok(last.or_else(|| events.dispatch()))
}

/// The `data` of the server-sent event being read.
#[derive(Default)]
struct EventStream {
    data: Vec<String>,
}

impl EventStream {
    /// Feed one line (its line ending included or not); returns the
    /// JSON-RPC response that a blank line completed, if any.
    fn line(&mut self, line: &str) -> Option<Value> {
        let line = line.trim_end_matches(['\n', '\r']);
        if line.is_empty() {
            return self.dispatch();
        }
        if let Some(value) = line.strip_prefix("data:") {
            self.data
                .push(value.strip_prefix(' ').unwrap_or(value).to_string());
        }
        None
    }

    fn dispatch(&mut self) -> Option<Value> {
        if self.data.is_empty() {
            return None;
        }
        let data = self.data.join("\n");
        self.data.clear();
        serde_json::from_str::<Value>(&data)
            .ok()
            .filter(|value| value.get("result").is_some() || value.get("error").is_some())
    }
}

#[cfg(test)]
fn rpc_response_from_event_stream(text: &str) -> Option<Value> {
    let mut events = EventStream::default();
    text.split_inclusive('\n')
        .find_map(|line| events.line(line))
        .or_else(|| events.dispatch())
}

pub(crate) fn should_refresh_on_401(www_authenticate: Option<&str>) -> bool {
    match www_authenticate {
        // Standard RFC 6750 Bearer challenge or empty header on 401: attempt single-flight refresh.
        None => true,
        Some(header) => {
            let lower = header.to_ascii_lowercase();
            lower.contains("bearer") || lower.contains("invalid_token")
        }
    }
}

fn unwrap_tool_result(result: Value) -> Result<Value, CloudError> {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if let Some(structured) = result
        .get("structuredContent")
        .filter(|v| !v.is_null())
        .cloned()
    {
        if is_error {
            let message = structured
                .get("message")
                .or_else(|| structured.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("Hosted MCP tool returned an error")
                .to_string();
            return Err(CloudError::McpRpc {
                code: TOOL_ERROR_CODE,
                message,
            });
        }
        return Ok(structured);
    }

    if let Some(content) = result.get("content").and_then(Value::as_array) {
        let first_text = content.iter().find_map(|item| {
            (item.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| item.get("text").and_then(Value::as_str))
                .flatten()
        });

        if is_error {
            return Err(CloudError::McpRpc {
                code: TOOL_ERROR_CODE,
                message: first_text
                    .unwrap_or("Hosted MCP tool returned an error")
                    .to_string(),
            });
        }

        if let Some(text) = first_text {
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                return Ok(parsed);
            }
            return Ok(json!({ "text": text }));
        }
    }

    if is_error {
        return Err(CloudError::McpRpc {
            code: TOOL_ERROR_CODE,
            message: "Hosted MCP tool returned an error".to_string(),
        });
    }

    Ok(result)
}

fn extract_download_url(payload: &Value) -> Option<String> {
    for pointer in [
        "/url",
        "/download_url",
        "/asset_url",
        "/model_url",
        "/data/url",
        "/result/url",
    ] {
        if let Some(url) = payload
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(url.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use tokio::net::TcpListener;

    use super::*;
    use crate::OAUTH_CLIENT_ID;
    use crate::oauth::OAuthMetadata;
    use crate::profile::{CloudProfile, Region};
    use crate::token_store::{StoredCredentials, TokenStore, now_unix_secs};

    #[derive(Clone, Default)]
    struct MockState {
        refresh_calls: Arc<AtomicUsize>,
        mcp_calls: Arc<AtomicUsize>,
        captured_args: Arc<parking_lot::Mutex<Option<Value>>>,
    }

    #[tokio::test]
    async fn mcp_401_triggers_single_flight_refresh_and_retries_download_model() {
        let state = MockState::default();

        async fn token_handler(State(state): State<MockState>) -> impl IntoResponse {
            state.refresh_calls.fetch_add(1, Ordering::SeqCst);
            (
                StatusCode::OK,
                Json(json!({
                    "access_token": "fresh_token_v2",
                    "refresh_token": "fresh_refresh_v2",
                    "token_type": "Bearer",
                    "expires_in": 3600
                })),
            )
        }

        async fn mcp_handler(
            State(state): State<MockState>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> impl IntoResponse {
            state.mcp_calls.fetch_add(1, Ordering::SeqCst);
            let auth = headers
                .get(http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();

            if auth == "Bearer stale_token_v1" {
                let mut resp_headers = HeaderMap::new();
                resp_headers.insert(
                    http::header::WWW_AUTHENTICATE,
                    "Bearer error=\"invalid_token\", error_description=\"expired\""
                        .parse()
                        .unwrap(),
                );
                return (
                    StatusCode::UNAUTHORIZED,
                    resp_headers,
                    Json(json!({"error": "invalid_token"})),
                );
            }

            assert_eq!(auth, "Bearer fresh_token_v2");
            assert_eq!(body["jsonrpc"], "2.0");
            assert_eq!(body["method"], "tools/call");
            assert_eq!(body["params"]["name"], "download_model");
            *state.captured_args.lock() = Some(body["params"]["arguments"].clone());

            (
                StatusCode::OK,
                HeaderMap::new(),
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": {
                        "structuredContent": {
                            "url": "https://assets.meshy.ai/models/task-42/model.glb?sig=ok",
                            "format": "glb"
                        }
                    }
                })),
            )
        }

        let app = Router::new()
            .route("/openapi/oauth/token", post(token_handler))
            .route("/mcp", post(mcp_handler))
            .with_state(state.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let base = format!("http://{addr}");
        let profile = CloudProfile {
            region: Region::Global,
            mcp_resource: format!("{base}/mcp"),
            oauth_issuer: base.clone(),
            web_origin: "https://www.meshy.ai".to_string(),
        };

        // Token looks valid locally (+3600s) so first call uses stale_token_v1 and hits 401.
        let now = now_unix_secs();
        store
            .save(&StoredCredentials {
                region: Region::Global,
                issuer: base,
                mcp_resource: profile.mcp_resource.clone(),
                client_id: OAUTH_CLIENT_ID.to_string(),
                access_token: "stale_token_v1".to_string(),
                refresh_token: Some("refresh_v1".to_string()),
                token_type: "Bearer".to_string(),
                scope: Some("mcp".to_string()),
                expires_at: now + 3600,
                generation: 1,
                updated_at: now,
                user_id: None,
                token_endpoint: None,
                sign_in_id: None,
                refresh_failed_at: None,
            })
            .unwrap();

        let metadata = OAuthMetadata::fallback(&profile);
        let auth = Arc::new(
            AuthManager::new(store, profile)
                .unwrap()
                .with_metadata_override(metadata)
                .without_env_api_key(),
        );
        let client = HostedMcpClient::new(auth);

        let result = client
            .download_model("task-42", "glb", Some("dcc:painter"), Some(true))
            .await
            .unwrap();

        assert_eq!(
            result.url,
            "https://assets.meshy.ai/models/task-42/model.glb?sig=ok"
        );
        assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.mcp_calls.load(Ordering::SeqCst), 2);

        let captured = state.captured_args.lock().clone().unwrap();
        assert_eq!(captured["task_id"], "task-42");
        assert_eq!(captured["format"], "glb");
        assert_eq!(captured["consumer"], "dcc:painter");
        assert_eq!(captured["no_zip"], true);

        server.abort();
    }

    #[tokio::test]
    async fn get_account_names_the_account_and_never_prints_the_email() {
        async fn mcp_handler(Json(body): Json<Value>) -> impl IntoResponse {
            assert_eq!(body["params"]["name"], "get_account");
            Json(json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"structuredContent": {
                    "email": "artist@example.com",
                    "tier": "pro",
                    "entitlements": {"can_download": true},
                }}
            }))
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mcp_url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let app = Router::new().route("/mcp", post(mcp_handler));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let temp = tempfile::tempdir().unwrap();
        let auth = signed_in_manager(&temp, &mcp_url);

        let account = HostedMcpClient::new(auth).get_account().await.unwrap();
        assert_eq!(account.email.as_deref(), Some("artist@example.com"));
        assert_eq!(account.plan.as_deref(), Some("pro"));
        assert!(!format!("{account:?}").contains("artist"));
        server.abort();
    }

    #[tokio::test]
    async fn a_call_timeout_ends_a_tool_request_that_gets_no_answer() {
        // Accepts connections and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mcp_url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let temp = tempfile::tempdir().unwrap();
        let auth = signed_in_manager(&temp, &mcp_url);

        let error = HostedMcpClient::new(auth)
            .with_call_timeout(Duration::from_millis(200))
            .get_account()
            .await
            .unwrap_err();
        assert!(
            matches!(&error, CloudError::Http(err) if err.is_timeout()),
            "{error:?}"
        );
    }

    /// The limit covers the whole answer: one that stops half-way is a timeout
    /// too, not an answer that cannot be read.
    #[tokio::test]
    async fn a_call_timeout_ends_an_answer_that_stops_half_way() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mcp_url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut [0; 4096]).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                      content-length: 100\r\n\r\n{",
                )
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let temp = tempfile::tempdir().unwrap();
        let auth = signed_in_manager(&temp, &mcp_url);

        let error = HostedMcpClient::new(auth)
            .with_call_timeout(Duration::from_millis(300))
            .get_account()
            .await
            .unwrap_err();
        // The gateway tells a failed answer from an unreachable Meshy by this.
        assert!(
            matches!(&error, CloudError::Http(err)
                if err.is_timeout() && (err.is_body() || err.is_decode())),
            "{error:?}"
        );
        server.abort();
    }

    /// A manager with a sign-in stored in `temp` that calls `mcp_url`.
    fn signed_in_manager(temp: &tempfile::TempDir, mcp_url: &str) -> Arc<AuthManager> {
        let store = TokenStore::new(temp.path());
        let now = now_unix_secs();
        store
            .save(&StoredCredentials {
                region: Region::Global,
                issuer: "http://127.0.0.1:9".to_string(),
                mcp_resource: mcp_url.to_string(),
                client_id: OAUTH_CLIENT_ID.to_string(),
                access_token: "token_v1".to_string(),
                refresh_token: None,
                token_type: "Bearer".to_string(),
                scope: None,
                expires_at: now + 3600,
                generation: 1,
                updated_at: now,
                user_id: None,
                token_endpoint: None,
                sign_in_id: None,
                refresh_failed_at: None,
            })
            .unwrap();
        let mut profile = CloudProfile::for_region(Region::Global);
        profile.mcp_resource = mcp_url.to_string();
        Arc::new(
            AuthManager::new(store, profile)
                .unwrap()
                .without_env_api_key(),
        )
    }

    #[tokio::test]
    async fn hosted_mcp_redirect_is_refused_with_the_oauth_wording() {
        let target_hits = Arc::new(AtomicUsize::new(0));
        let hits = target_hits.clone();
        let target = Router::new().fallback(move || {
            let hits = hits.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let target_server = tokio::spawn(async move {
            let _ = axum::serve(listener, target).await;
        });

        let app = Router::new().route(
            "/mcp",
            post(move || {
                let location = target_url.clone();
                async move {
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [(http::header::LOCATION, location)],
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let profile = CloudProfile {
            region: Region::Global,
            mcp_resource: format!("{base}/mcp"),
            oauth_issuer: base.clone(),
            web_origin: "https://www.meshy.ai".to_string(),
        };
        let now = now_unix_secs();
        store
            .save(&StoredCredentials {
                region: Region::Global,
                issuer: base,
                mcp_resource: profile.mcp_resource.clone(),
                client_id: OAUTH_CLIENT_ID.to_string(),
                access_token: "access_v1".to_string(),
                refresh_token: Some("refresh_v1".to_string()),
                token_type: "Bearer".to_string(),
                scope: Some("mcp".to_string()),
                expires_at: now + 3600,
                generation: 1,
                updated_at: now,
                user_id: None,
                token_endpoint: None,
                sign_in_id: None,
                refresh_failed_at: None,
            })
            .unwrap();
        let metadata = OAuthMetadata::fallback(&profile);
        let auth = Arc::new(
            AuthManager::new(store, profile)
                .unwrap()
                .with_metadata_override(metadata)
                .without_env_api_key(),
        );

        let err = HostedMcpClient::new(auth)
            .call_tool("list_tasks", json!({}))
            .await
            .unwrap_err();
        match err {
            CloudError::HttpStatus {
                status, message, ..
            } => {
                assert_eq!(status, 307);
                assert!(message.starts_with("redirect refused"), "{message}");
            }
            other => panic!("expected a refused redirect, got {other:?}"),
        }
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);

        server.abort();
        target_server.abort();
    }

    /// A Streamable HTTP server refuses a client that does not accept both
    /// JSON and an event stream, and may answer with the stream.
    #[tokio::test]
    async fn hosted_mcp_accepts_json_or_an_event_stream() {
        let app = Router::new().route(
            "/mcp",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                let accept = headers
                    .get(http::header::ACCEPT)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                    return (StatusCode::BAD_REQUEST, HeaderMap::new(), String::new());
                }
                let notification = json!({"jsonrpc": "2.0", "method": "notifications/progress"});
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": {"structuredContent": {"balance": 42}}
                });
                let mut headers = HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    "text/event-stream".parse().unwrap(),
                );
                (
                    StatusCode::OK,
                    headers,
                    format!(
                        "event: message\ndata: {notification}\n\nevent: message\ndata: {response}\n\n"
                    ),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let profile = CloudProfile {
            region: Region::Global,
            mcp_resource: format!("{base}/mcp"),
            oauth_issuer: base.clone(),
            web_origin: "https://www.meshy.ai".to_string(),
        };
        let now = now_unix_secs();
        store
            .save(&StoredCredentials {
                region: Region::Global,
                issuer: base,
                mcp_resource: profile.mcp_resource.clone(),
                client_id: OAUTH_CLIENT_ID.to_string(),
                access_token: "access_v1".to_string(),
                refresh_token: Some("refresh_v1".to_string()),
                token_type: "Bearer".to_string(),
                scope: None,
                expires_at: now + 3600,
                generation: 1,
                updated_at: now,
                user_id: None,
                token_endpoint: None,
                sign_in_id: None,
                refresh_failed_at: None,
            })
            .unwrap();
        let metadata = OAuthMetadata::fallback(&profile);
        let auth = Arc::new(
            AuthManager::new(store, profile)
                .unwrap()
                .with_metadata_override(metadata)
                .without_env_api_key(),
        );

        let balance = HostedMcpClient::new(auth).get_balance().await.unwrap();
        assert_eq!(balance["balance"], 42);

        server.abort();
    }

    /// A server may keep the event stream open after it answered: the
    /// answer is used as soon as it arrives.
    #[tokio::test]
    async fn an_answer_on_an_open_event_stream_is_not_waited_past() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            // Headers, then as many body bytes as they announce.
            let body_len = loop {
                let n = socket.read(&mut buf).await.unwrap();
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                if let Some(end) = text.find("\r\n\r\n") {
                    let len = text
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                    break end + 4 + len;
                }
            };
            while request.len() < body_len {
                let n = socket.read(&mut buf).await.unwrap();
                request.extend_from_slice(&buf[..n]);
            }
            let events = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n\
                          event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"structuredContent\":{\"balance\":7}}}\n\n";
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
            let chunk = format!("{:x}\r\n{events}\r\n", events.len());
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(chunk.as_bytes()).await.unwrap();
            // Never ends the stream.
            tokio::time::sleep(Duration::from_secs(3600)).await;
        });

        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let profile = CloudProfile {
            region: Region::Global,
            mcp_resource: format!("{base}/mcp"),
            oauth_issuer: base.clone(),
            web_origin: "https://web.example.test".to_string(),
        };
        let now = now_unix_secs();
        store
            .save(&StoredCredentials {
                region: Region::Global,
                issuer: base,
                mcp_resource: profile.mcp_resource.clone(),
                client_id: OAUTH_CLIENT_ID.to_string(),
                access_token: "access_v1".to_string(),
                refresh_token: Some("refresh_v1".to_string()),
                token_type: "Bearer".to_string(),
                scope: None,
                expires_at: now + 3600,
                generation: 1,
                updated_at: now,
                user_id: None,
                token_endpoint: None,
                sign_in_id: None,
                refresh_failed_at: None,
            })
            .unwrap();
        let metadata = OAuthMetadata::fallback(&profile);
        let auth = Arc::new(
            AuthManager::new(store, profile)
                .unwrap()
                .with_metadata_override(metadata)
                .without_env_api_key(),
        );

        let balance = tokio::time::timeout(
            Duration::from_secs(10),
            HostedMcpClient::new(auth).get_balance(),
        )
        .await
        .expect("the answer arrived; the open stream was not waited for")
        .unwrap();
        assert_eq!(balance["balance"], 7);

        server.abort();
    }

    #[test]
    fn an_event_stream_without_a_response_is_not_one() {
        assert_eq!(
            rpc_response_from_event_stream("data: {\"jsonrpc\":\"2.0\",\"method\":\"x\"}\n\n"),
            None
        );
        assert_eq!(
            rpc_response_from_event_stream("data: {\"result\":\ndata: 1}\n\n")
                .map(|v| v["result"].clone()),
            Some(json!(1))
        );
    }
}
