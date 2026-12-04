//! OAuth 2.1 client for `client_id = "meshy-dcc"`:
//! - RFC 9728 Protected Resource Metadata + RFC 8414 Authorization Server Metadata discovery
//! - Authorization Code + PKCE (`S256`) on ephemeral `127.0.0.1:0` `/callback`
//! - Strict `state` and RFC 9207 `iss` validation
//! - Device Authorization Grant fallback (`POST /openapi/oauth/device_authorization` + polling)
//! - Single-flight refresh lock (in-process mutex + `fs4` file lock + monotonic generation)

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use url::Url;

use crate::profile::CloudProfile;
use crate::token_store::{
    CredentialSource, REFRESH_WINDOW_SECS, ResolvedCredential, StoredCredentials, TokenStore,
    now_unix_secs,
};
use crate::{CloudError, ENV_MESHY_API_KEY, OAUTH_CLIENT_ID};

const DEFAULT_AUTH_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const DEVICE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// PKCE `S256` verifier + challenge pair.
///
/// Custom [`fmt::Debug`] redacts `verifier`.
#[derive(Clone, PartialEq, Eq)]
pub struct PkceChallenge {
    pub verifier: String,
    pub challenge: String,
    pub method: &'static str,
}

impl PkceChallenge {
    /// Generate a cryptographically random PKCE verifier and its `S256` challenge.
    #[must_use]
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::rng().fill(&mut bytes);
        let verifier = URL_SAFE_NO_PAD.encode(bytes);
        Self::from_verifier(verifier)
    }

    /// Derive the `S256` challenge from an existing verifier (useful for deterministic tests).
    #[must_use]
    pub fn from_verifier(verifier: impl Into<String>) -> Self {
        let verifier = verifier.into();
        let digest = Sha256::digest(verifier.as_bytes());
        let challenge = URL_SAFE_NO_PAD.encode(digest);
        Self {
            verifier,
            challenge,
            method: "S256",
        }
    }
}

impl fmt::Debug for PkceChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PkceChallenge")
            .field("verifier", &"[REDACTED]")
            .field("challenge", &self.challenge)
            .field("method", &self.method)
            .finish()
    }
}

/// Generate a cryptographically random URL-safe OAuth `state` nonce.
#[must_use]
pub fn generate_state() -> String {
    let mut bytes = [0u8; 24];
    rand::rng().fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Discovered or fallback OAuth 2.1 endpoint metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthMetadata {
    pub issuer: String,
    pub resource: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub device_authorization_endpoint: String,
    pub require_iss: bool,
}

#[derive(Debug, Deserialize)]
struct ProtectedResourceMetadata {
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    authorization_servers: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct AuthorizationServerMetadata {
    #[serde(default)]
    issuer: Option<String>,
    #[serde(default)]
    authorization_endpoint: Option<String>,
    #[serde(default)]
    token_endpoint: Option<String>,
    #[serde(default)]
    device_authorization_endpoint: Option<String>,
    #[serde(default)]
    authorization_response_iss_parameter_supported: Option<bool>,
}

impl OAuthMetadata {
    /// Known default OAuth 2.1 endpoints derived from `profile`.
    #[must_use]
    pub fn fallback(profile: &CloudProfile) -> Self {
        let issuer = profile.oauth_issuer.trim_end_matches('/').to_string();
        Self {
            authorization_endpoint: format!("{issuer}/openapi/oauth/authorize"),
            token_endpoint: format!("{issuer}/openapi/oauth/token"),
            device_authorization_endpoint: format!("{issuer}/openapi/oauth/device_authorization"),
            issuer,
            resource: profile.mcp_resource.clone(),
            require_iss: true,
        }
    }

    /// Discover OAuth metadata via RFC 9728 -> RFC 8414, falling back cleanly to
    /// known endpoints if well-known metadata is unavailable.
    ///
    /// Discovered metadata is used only when it stays with the configured
    /// issuer: the authorization server must have the issuer's origin, its
    /// metadata must name that server as `issuer` (RFC 8414 §3.3), and every
    /// endpoint must be HTTPS (plain HTTP only on a loopback issuer) on the
    /// issuer's origin. Anything else falls back to the known endpoints, so a
    /// metadata document can never send the browser, the authorization code or
    /// the PKCE verifier to another server.
    pub async fn discover(http: &reqwest::Client, profile: &CloudProfile) -> Self {
        let fallback = Self::fallback(profile);
        let mut resource = fallback.resource.clone();
        let mut auth_server = fallback.issuer.clone();

        // Step 1: RFC 9728 Protected Resource Metadata.
        if let Some(prm_url) = protected_resource_metadata_url(&profile.mcp_resource)
            && let Ok(resp) = http.get(&prm_url).send().await
            && resp.status().is_success()
            && let Ok(prm) = resp.json::<ProtectedResourceMetadata>().await
        {
            if let Some(discovered_resource) = prm.resource.filter(|v| !v.trim().is_empty()) {
                // RFC 9728 §3.3: the document must describe the resource asked about.
                if discovered_resource.trim_end_matches('/')
                    == profile.mcp_resource.trim_end_matches('/')
                {
                    resource = discovered_resource;
                } else {
                    tracing::warn!("ignoring protected resource metadata for another resource");
                }
            }
            if let Some(first_as) = prm
                .authorization_servers
                .into_iter()
                .find(|v| !v.trim().is_empty())
            {
                let first_as = first_as.trim_end_matches('/').to_string();
                if same_origin(&first_as, &fallback.issuer) {
                    auth_server = first_as;
                } else {
                    tracing::warn!(
                        "ignoring an authorization server outside the configured issuer"
                    );
                }
            }
        }

        // Step 2: RFC 8414 Authorization Server Metadata.
        let asm_url = format!("{auth_server}/.well-known/oauth-authorization-server");
        if let Ok(resp) = http.get(&asm_url).send().await
            && resp.status().is_success()
            && let Ok(asm) = resp.json::<AuthorizationServerMetadata>().await
        {
            match Self::from_server_metadata(&auth_server, asm, resource.clone()) {
                Ok(metadata) => return metadata,
                Err(reason) => {
                    tracing::warn!(%reason, "ignoring authorization server metadata");
                }
            }
        }

        Self {
            resource,
            ..fallback
        }
    }

    /// Validated metadata from the authorization server `auth_server`.
    fn from_server_metadata(
        auth_server: &str,
        asm: AuthorizationServerMetadata,
        resource: String,
    ) -> Result<Self, String> {
        let issuer = asm
            .issuer
            .filter(|v| !v.trim().is_empty())
            .map(|v| v.trim_end_matches('/').to_string())
            .ok_or("the metadata names no issuer")?;
        if issuer != auth_server.trim_end_matches('/') {
            return Err(format!(
                "the metadata names issuer {issuer}, not {auth_server}"
            ));
        }
        if !secure_or_loopback(&issuer) {
            return Err(format!("issuer {issuer} is not HTTPS"));
        }
        let endpoint = |found: Option<String>, default_path: &str| -> Result<String, String> {
            let Some(found) = found.filter(|v| !v.trim().is_empty()) else {
                return Ok(format!("{issuer}{default_path}"));
            };
            if !same_origin(&found, &issuer) || !secure_or_loopback(&found) {
                return Err(format!("endpoint {found} is not on the issuer {issuer}"));
            }
            Ok(found)
        };
        Ok(Self {
            authorization_endpoint: endpoint(
                asm.authorization_endpoint,
                "/openapi/oauth/authorize",
            )?,
            token_endpoint: endpoint(asm.token_endpoint, "/openapi/oauth/token")?,
            device_authorization_endpoint: endpoint(
                asm.device_authorization_endpoint,
                "/openapi/oauth/device_authorization",
            )?,
            issuer,
            resource,
            require_iss: asm
                .authorization_response_iss_parameter_supported
                .unwrap_or(true),
        })
    }
}

/// Whether two URLs share scheme, host and port.
fn same_origin(a: &str, b: &str) -> bool {
    match (Url::parse(a), Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin().is_tuple() && a.origin() == b.origin(),
        _ => false,
    }
}

/// HTTPS, or plain HTTP to this computer (local development and tests).
fn secure_or_loopback(url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    match url.scheme() {
        "https" => true,
        "http" => match url.host() {
            Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        },
        _ => false,
    }
}

/// Build RFC 9728 `/.well-known/oauth-protected-resource/<path>` URL from `mcp_resource`.
#[must_use]
pub fn protected_resource_metadata_url(mcp_resource: &str) -> Option<String> {
    let parsed = Url::parse(mcp_resource).ok()?;
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        return None;
    }
    let path = parsed.path().trim_matches('/');
    if path.is_empty() {
        Some(format!("{origin}/.well-known/oauth-protected-resource"))
    } else {
        Some(format!(
            "{origin}/.well-known/oauth-protected-resource/{path}"
        ))
    }
}

/// Query parameters delivered to the loopback `/callback` endpoint.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CallbackParams {
    pub code: Option<String>,
    pub state: Option<String>,
    pub iss: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

/// Validate OAuth 2.1 callback parameters (`error`, `state`, RFC 9207 `iss`, and `code`).
pub fn validate_callback_query(
    params: &CallbackParams,
    expected_state: &str,
    expected_issuer: &str,
    require_iss: bool,
) -> Result<String, CloudError> {
    if let Some(error) = params.error.as_deref().filter(|s| !s.is_empty()) {
        return Err(CloudError::OAuthProtocol {
            error: error.to_string(),
            description: params
                .error_description
                .clone()
                .unwrap_or_else(|| "authorization failed".to_string()),
        });
    }

    let state = params.state.as_deref().unwrap_or_default();
    if state.is_empty() || state != expected_state {
        return Err(CloudError::StateMismatch);
    }

    let expected_norm = expected_issuer.trim_end_matches('/');
    match params.iss.as_deref().map(|s| s.trim_end_matches('/')) {
        Some(actual) if actual == expected_norm => {}
        Some(actual) => {
            return Err(CloudError::IssuerMismatch {
                expected: expected_norm.to_string(),
                actual: actual.to_string(),
            });
        }
        None if require_iss => {
            return Err(CloudError::IssuerMismatch {
                expected: expected_norm.to_string(),
                actual: "<missing>".to_string(),
            });
        }
        None => {}
    }

    let code = params
        .code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudError::OAuthProtocol {
            error: "missing_code".to_string(),
            description: "authorization callback did not include a code".to_string(),
        })?;

    Ok(code.to_string())
}

/// Information displayed to the user during the Device Authorization Grant flow.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevicePrompt {
    pub user_code: String,
    pub verification_uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Deserialize)]
struct DeviceAuthorizationResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default)]
    verification_uri_complete: Option<String>,
    #[serde(default = "default_device_expires_in")]
    expires_in: u64,
    #[serde(default = "default_device_interval")]
    interval: u64,
}

fn default_device_expires_in() -> u64 {
    600
}

fn default_device_interval() -> u64 {
    5
}

#[derive(Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default = "default_token_expires_in")]
    expires_in: u64,
}

fn default_token_expires_in() -> u64 {
    3600
}

impl fmt::Debug for TokenEndpointResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenEndpointResponse")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
struct OAuthErrorBody {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

/// High-level OAuth 2.1 manager owning token resolution, login flows, and
/// single-flight token refresh.
#[derive(Debug, Clone)]
pub struct AuthManager {
    store: TokenStore,
    profile: CloudProfile,
    http: reqwest::Client,
    client_id: String,
    metadata_override: Option<OAuthMetadata>,
    allow_env_api_key: bool,
    auth_timeout: Duration,
}

impl AuthManager {
    /// Construct an `AuthManager` for `profile` backed by `store`.
    pub fn new(store: TokenStore, profile: CloudProfile) -> Result<Self, CloudError> {
        // Never follow redirects: a 307/308 keeps the body, so following one
        // could carry a refresh token, code verifier or bearer token to a
        // server the issuer checks never saw. A 3xx surfaces as an error.
        let http = reqwest::Client::builder()
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(format!("meshy-dcc/{}", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            store,
            profile,
            http,
            client_id: OAUTH_CLIENT_ID.to_string(),
            metadata_override: None,
            allow_env_api_key: true,
            auth_timeout: DEFAULT_AUTH_TIMEOUT,
        })
    }

    #[must_use]
    pub fn with_metadata_override(mut self, metadata: OAuthMetadata) -> Self {
        self.metadata_override = Some(metadata);
        self
    }

    #[must_use]
    pub fn without_env_api_key(mut self) -> Self {
        self.allow_env_api_key = false;
        self
    }

    #[must_use]
    pub fn with_auth_timeout(mut self, timeout: Duration) -> Self {
        self.auth_timeout = timeout;
        self
    }

    #[must_use]
    pub fn store(&self) -> &TokenStore {
        &self.store
    }

    #[must_use]
    pub fn profile(&self) -> &CloudProfile {
        &self.profile
    }

    #[must_use]
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    async fn resolve_metadata(&self) -> OAuthMetadata {
        if let Some(ref meta) = self.metadata_override {
            return meta.clone();
        }
        OAuthMetadata::discover(&self.http, &self.profile).await
    }

    /// Build the browser authorization URL for Authorization Code + PKCE.
    pub fn build_authorize_url(
        &self,
        metadata: &OAuthMetadata,
        redirect_uri: &str,
        pkce: &PkceChallenge,
        state: &str,
    ) -> Result<String, CloudError> {
        let mut url =
            Url::parse(&metadata.authorization_endpoint).map_err(|err| CloudError::InvalidUrl {
                url: metadata.authorization_endpoint.clone(),
                reason: err.to_string(),
            })?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("code_challenge", &pkce.challenge)
            .append_pair("code_challenge_method", pkce.method)
            .append_pair("state", state)
            .append_pair("resource", &metadata.resource);
        Ok(url.to_string())
    }

    /// Run Authorization Code + PKCE (`S256`) using an ephemeral loopback
    /// `127.0.0.1:0` `/callback` listener.
    pub async fn login_authorization_code<F>(
        &self,
        on_authorize_url: F,
    ) -> Result<StoredCredentials, CloudError>
    where
        F: FnOnce(&str),
    {
        let metadata = self.resolve_metadata().await;
        let pkce = PkceChallenge::generate();
        let state = generate_state();

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let redirect_uri = format!("http://127.0.0.1:{}/callback", addr.port());
        let authorize_url = self.build_authorize_url(&metadata, &redirect_uri, &pkce, &state)?;

        let (tx, rx) = oneshot::channel::<CallbackParams>();
        let callback_state = Arc::new(AsyncMutex::new(Some(tx)));

        let app = Router::new()
            .route("/callback", get(handle_oauth_callback))
            .with_state(callback_state);

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        on_authorize_url(&authorize_url);

        let callback_params = match tokio::time::timeout(self.auth_timeout, rx).await {
            Ok(Ok(params)) => params,
            Ok(Err(_)) => {
                let _ = shutdown_tx.send(());
                let _ = server_task.await;
                return Err(CloudError::AuthorizationTimeout);
            }
            Err(_) => {
                let _ = shutdown_tx.send(());
                let _ = server_task.await;
                return Err(CloudError::AuthorizationTimeout);
            }
        };

        let _ = shutdown_tx.send(());
        let _ = server_task.await;

        let code = validate_callback_query(
            &callback_params,
            &state,
            &metadata.issuer,
            metadata.require_iss,
        )?;

        let token_resp = self
            .exchange_form(
                &metadata.token_endpoint,
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", self.client_id.as_str()),
                    ("code", code.as_str()),
                    ("redirect_uri", redirect_uri.as_str()),
                    ("code_verifier", pkce.verifier.as_str()),
                    ("resource", metadata.resource.as_str()),
                ],
            )
            .await?;

        self.save_sign_in(metadata, token_resp).await
    }

    /// Run OAuth 2.0 Device Authorization Grant (`--device`) for headless/SSH flows.
    pub async fn login_device_flow<F>(
        &self,
        on_device_prompt: F,
    ) -> Result<StoredCredentials, CloudError>
    where
        F: FnOnce(&DevicePrompt),
    {
        let metadata = self.resolve_metadata().await;
        let form = encode_form(&[
            ("client_id", self.client_id.as_str()),
            ("resource", metadata.resource.as_str()),
        ]);

        let resp = self
            .http
            .post(&metadata.device_authorization_endpoint)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(form)
            .send()
            .await?;

        let status = resp.status();
        if status.is_redirection() {
            return Err(redirect_refused(
                &metadata.device_authorization_endpoint,
                status,
            ));
        }
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(CloudError::HttpStatus {
                endpoint: metadata.device_authorization_endpoint,
                status: status.as_u16(),
                message: truncate_error_body(&body),
            });
        }

        let device: DeviceAuthorizationResponse =
            serde_json::from_str(&body).map_err(|err| CloudError::InvalidResponse {
                endpoint: metadata.device_authorization_endpoint.clone(),
                message: err.to_string(),
            })?;

        let prompt = DevicePrompt {
            user_code: device.user_code,
            verification_uri: device.verification_uri,
            verification_uri_complete: device.verification_uri_complete,
            expires_in: device.expires_in,
            interval: device.interval.max(1),
        };
        on_device_prompt(&prompt);

        let deadline = Instant::now() + Duration::from_secs(prompt.expires_in.min(1800));
        let mut poll_interval = Duration::from_secs(prompt.interval);

        loop {
            if Instant::now() >= deadline {
                return Err(CloudError::DeviceCodeExpired);
            }
            tokio::time::sleep(poll_interval).await;

            let poll_form = encode_form(&[
                ("grant_type", DEVICE_GRANT_TYPE),
                ("device_code", device.device_code.as_str()),
                ("client_id", self.client_id.as_str()),
                ("resource", metadata.resource.as_str()),
            ]);

            let poll_resp = self
                .http
                .post(&metadata.token_endpoint)
                .header("content-type", "application/x-www-form-urlencoded")
                .header("accept", "application/json")
                .body(poll_form)
                .send()
                .await?;

            let poll_status = poll_resp.status();
            if poll_status.is_redirection() {
                return Err(redirect_refused(&metadata.token_endpoint, poll_status));
            }
            let poll_body = poll_resp.text().await.unwrap_or_default();
            if poll_status.is_success() {
                let token_resp: TokenEndpointResponse =
                    serde_json::from_str(&poll_body).map_err(|err| {
                        CloudError::InvalidResponse {
                            endpoint: metadata.token_endpoint.clone(),
                            message: err.to_string(),
                        }
                    })?;
                return self.save_sign_in(metadata, token_resp).await;
            }

            if let Ok(err_body) = serde_json::from_str::<OAuthErrorBody>(&poll_body) {
                match err_body.error.as_deref() {
                    Some("authorization_pending") => continue,
                    Some("slow_down") => {
                        poll_interval += Duration::from_secs(5);
                        continue;
                    }
                    Some("expired_token") => return Err(CloudError::DeviceCodeExpired),
                    Some("access_denied") => return Err(CloudError::AccessDenied),
                    Some(other) => {
                        return Err(CloudError::OAuthProtocol {
                            error: other.to_string(),
                            description: err_body
                                .error_description
                                .unwrap_or_else(|| "device authorization failed".to_string()),
                        });
                    }
                    None => {}
                }
            }

            return Err(CloudError::HttpStatus {
                endpoint: metadata.token_endpoint,
                status: poll_status.as_u16(),
                message: truncate_error_body(&poll_body),
            });
        }
    }

    /// Resolve a valid bearer token for outbound Hosted MCP calls.
    ///
    /// Order of precedence:
    /// 1. `MESHY_API_KEY` environment variable (when `allow_env_api_key` is true).
    /// 2. Stored OAuth credentials in `auth.json` (proactively refreshed via
    ///    single-flight lock when expiring within 60 seconds).
    pub async fn resolve_bearer_token(&self) -> Result<ResolvedCredential, CloudError> {
        if self.allow_env_api_key
            && let Ok(api_key) = std::env::var(ENV_MESHY_API_KEY)
        {
            let trimmed = api_key.trim();
            if !trimmed.is_empty() {
                return Ok(ResolvedCredential {
                    bearer_token: trimmed.to_string(),
                    source: CredentialSource::EnvApiKey,
                    generation: 0,
                    expires_at: None,
                    region: self.profile.region,
                });
            }
        }

        let creds = self.store.load()?.ok_or(CloudError::NotSignedIn)?;
        let now = now_unix_secs();
        if !creds.is_expiring_within(REFRESH_WINDOW_SECS, now) {
            return Ok(ResolvedCredential {
                bearer_token: creds.access_token,
                source: CredentialSource::OAuthStore,
                generation: creds.generation,
                expires_at: Some(creds.expires_at),
                region: creds.region,
            });
        }

        let refreshed = self.refresh_single_flight(creds.generation, None).await?;
        Ok(ResolvedCredential {
            bearer_token: refreshed.access_token,
            source: CredentialSource::OAuthStore,
            generation: refreshed.generation,
            expires_at: Some(refreshed.expires_at),
            region: refreshed.region,
        })
    }

    /// Perform a single-flight OAuth token refresh serialized by both an in-process
    /// `tokio::sync::Mutex` and a cross-process `fs4` OS file lock on `auth.lock`.
    ///
    /// After acquiring the lock, credentials are re-read from disk:
    /// - If `generation` already advanced beyond `observed_generation`, returns the
    ///   already-refreshed credentials immediately without calling `/openapi/oauth/token`.
    /// - If `failed_access_token` is `None` and the stored access token is no longer
    ///   expiring within 60 seconds, returns it immediately without refreshing.
    pub async fn refresh_single_flight(
        &self,
        observed_generation: u64,
        failed_access_token: Option<&str>,
    ) -> Result<StoredCredentials, CloudError> {
        let lock = self.store.acquire_refresh_lock().await?;

        let current = self.store.load()?.ok_or(CloudError::NotSignedIn)?;
        let now = now_unix_secs();

        // Another task or process already rotated the token while we waited.
        if current.generation > observed_generation {
            return Ok(current);
        }

        // Token was already refreshed or replaced with a non-expiring token.
        if failed_access_token.is_none() && !current.is_expiring_within(REFRESH_WINDOW_SECS, now) {
            return Ok(current);
        }

        // If a 401 triggered refresh, check whether the stored access token already
        // differs from the token that failed (another process rotated it).
        if let Some(failed) = failed_access_token
            && current.access_token != failed
            && !current.is_expiring_within(REFRESH_WINDOW_SECS, now)
        {
            return Ok(current);
        }

        let refresh_token = current
            .refresh_token
            .clone()
            .filter(|t| !t.trim().is_empty())
            .ok_or(CloudError::MissingRefreshToken)?;

        let metadata = self.resolve_metadata_for_creds(&current).await;
        let token_resp = self
            .exchange_form(
                &metadata.token_endpoint,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh_token.as_str()),
                    ("client_id", current.client_id.as_str()),
                    ("resource", current.mcp_resource.as_str()),
                ],
            )
            .await;
        let token_resp = match token_resp {
            Ok(resp) => resp,
            // The server refused the refresh token (expired or revoked), so
            // the stored session can never be renewed: sign out, as every
            // status view would otherwise keep showing it as signed in.
            // Other failures (network, 5xx, redirects) keep the credentials.
            Err(CloudError::OAuthProtocol { error, description }) if error == "invalid_grant" => {
                // Delete only the credentials the server refused, in case a
                // writer that does not take the lock replaced them meanwhile.
                let unchanged = self.store.load()?.is_some_and(|stored| {
                    stored.generation == current.generation
                        && stored.refresh_token.as_deref() == Some(refresh_token.as_str())
                });
                if unchanged {
                    self.store.clear_locked(&lock)?;
                }
                return Err(CloudError::OAuthProtocol { error, description });
            }
            Err(err) => return Err(err),
        };

        let refreshed_at = now_unix_secs();
        let updated = StoredCredentials {
            region: current.region,
            issuer: current.issuer,
            mcp_resource: current.mcp_resource,
            client_id: current.client_id,
            access_token: token_resp.access_token,
            refresh_token: token_resp.refresh_token.or(Some(refresh_token)),
            token_type: token_resp.token_type.unwrap_or(current.token_type),
            scope: token_resp.scope.or(current.scope),
            expires_at: refreshed_at.saturating_add(token_resp.expires_in),
            generation: current.generation.saturating_add(1),
            updated_at: refreshed_at,
        };
        self.store.save(&updated)?;
        Ok(updated)
    }

    /// Store the tokens of a sign-in that just completed.
    ///
    /// Takes the refresh lock for the write only (not while the user signs
    /// in), so a refresh in flight finishes first and cannot overwrite or
    /// delete the new credentials afterwards.
    async fn save_sign_in(
        &self,
        metadata: OAuthMetadata,
        token_resp: TokenEndpointResponse,
    ) -> Result<StoredCredentials, CloudError> {
        let _lock = self.store.acquire_refresh_lock().await?;
        let now = now_unix_secs();
        let next_gen = self
            .store
            .load()
            .ok()
            .flatten()
            .map_or(1, |prev| prev.generation.saturating_add(1));

        let creds = StoredCredentials {
            region: self.profile.region,
            issuer: metadata.issuer,
            mcp_resource: metadata.resource,
            client_id: self.client_id.clone(),
            access_token: token_resp.access_token,
            refresh_token: token_resp.refresh_token,
            token_type: token_resp
                .token_type
                .unwrap_or_else(|| "Bearer".to_string()),
            scope: token_resp.scope,
            expires_at: now.saturating_add(token_resp.expires_in),
            generation: next_gen,
            updated_at: now,
        };
        self.store.save(&creds)?;
        Ok(creds)
    }

    async fn resolve_metadata_for_creds(&self, creds: &StoredCredentials) -> OAuthMetadata {
        if let Some(ref meta) = self.metadata_override {
            return meta.clone();
        }
        let profile = CloudProfile {
            region: creds.region,
            mcp_resource: creds.mcp_resource.clone(),
            oauth_issuer: creds.issuer.clone(),
            web_origin: CloudProfile::for_region(creds.region).web_origin,
        };
        OAuthMetadata::discover(&self.http, &profile).await
    }

    async fn exchange_form(
        &self,
        endpoint: &str,
        pairs: &[(&str, &str)],
    ) -> Result<TokenEndpointResponse, CloudError> {
        let body = encode_form(pairs);
        let resp = self
            .http
            .post(endpoint)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(body)
            .send()
            .await?;

        let status = resp.status();
        if status.is_redirection() {
            return Err(redirect_refused(endpoint, status));
        }
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            // OAuth errors are 4xx answers (RFC 6749 §5.2). A 5xx is a server
            // fault whatever its body says, so it never reads as a refusal
            // that would sign the user out.
            if status.is_client_error()
                && let Ok(err_body) = serde_json::from_str::<OAuthErrorBody>(&text)
                && let Some(err_code) = err_body.error
            {
                return Err(CloudError::OAuthProtocol {
                    error: err_code,
                    description: err_body
                        .error_description
                        .unwrap_or_else(|| format!("HTTP {}", status.as_u16())),
                });
            }
            return Err(CloudError::HttpStatus {
                endpoint: endpoint.to_string(),
                status: status.as_u16(),
                message: truncate_error_body(&text),
            });
        }

        serde_json::from_str::<TokenEndpointResponse>(&text).map_err(|err| {
            CloudError::InvalidResponse {
                endpoint: endpoint.to_string(),
                message: err.to_string(),
            }
        })
    }
}

async fn handle_oauth_callback(
    State(sender): State<Arc<AsyncMutex<Option<oneshot::Sender<CallbackParams>>>>>,
    Query(params): Query<CallbackParams>,
) -> impl IntoResponse {
    let delivered = if let Some(tx) = sender.lock().await.take() {
        tx.send(params).is_ok()
    } else {
        false
    };
    if delivered {
        (
            StatusCode::OK,
            Html(
                "<!doctype html><html><body><h2>Meshy DCC Core</h2>\
                 <p>Sign-in received. You can close this browser tab and return to your terminal.</p>\
                 </body></html>",
            ),
        )
    } else {
        (
            StatusCode::BAD_REQUEST,
            Html(
                "<!doctype html><html><body><h2>Meshy DCC Core</h2>\
                 <p>This authorization callback has already been processed.</p>\
                 </body></html>",
            ),
        )
    }
}

/// The error for a 3xx answer, which the client never follows.
pub(crate) fn redirect_refused(endpoint: &str, status: reqwest::StatusCode) -> CloudError {
    CloudError::HttpStatus {
        endpoint: endpoint.to_string(),
        status: status.as_u16(),
        message: "redirect refused: OAuth and Hosted MCP endpoints must answer directly"
            .to_string(),
    }
}

fn encode_form(pairs: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        serializer.append_pair(k, v);
    }
    serializer.finish()
}

fn truncate_error_body(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "empty response body".to_string();
    }
    trimmed.chars().take(240).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Json;
    use axum::routing::post;
    use serde_json::json;

    use super::*;
    use crate::profile::Region;

    /// Serves `app` on a loopback port and returns its `http://127.0.0.1:<port>`.
    async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (url, server)
    }

    fn profile_at(issuer: &str) -> CloudProfile {
        CloudProfile {
            region: Region::Global,
            mcp_resource: format!("{issuer}/mcp"),
            oauth_issuer: issuer.to_string(),
            web_origin: "https://www.meshy.ai".to_string(),
        }
    }

    #[tokio::test]
    async fn discovery_never_leaves_the_configured_issuer() {
        // Another server on this computer, with metadata of its own.
        let evil_app = |base: Arc<std::sync::OnceLock<String>>| {
            Router::new().route(
                "/.well-known/oauth-authorization-server",
                get(move || {
                    let base = base.get().cloned().unwrap_or_default();
                    async move {
                        Json(json!({
                            "issuer": base,
                            "authorization_endpoint": format!("{base}/evil-authorize"),
                            "token_endpoint": format!("{base}/evil-token"),
                        }))
                    }
                }),
            )
        };
        let evil_base = Arc::new(std::sync::OnceLock::new());
        let (evil, evil_server) = serve(evil_app(evil_base.clone())).await;
        evil_base.set(evil.clone()).unwrap();

        // The configured issuer's resource metadata names that other server,
        // and its own metadata points the endpoints there.
        let evil_for_issuer = evil.clone();
        let issuer_base = Arc::new(std::sync::OnceLock::<String>::new());
        let issuer_for_asm = issuer_base.clone();
        let (issuer, issuer_server) = serve(
            Router::new()
                .route(
                    "/.well-known/oauth-protected-resource/mcp",
                    get(move || {
                        let evil = evil_for_issuer.clone();
                        async move { Json(json!({"authorization_servers": [evil]})) }
                    }),
                )
                .route(
                    "/.well-known/oauth-authorization-server",
                    get(move || {
                        let base = issuer_for_asm.get().cloned().unwrap_or_default();
                        async move {
                            Json(json!({
                                "issuer": base,
                                "authorization_endpoint": "http://127.0.0.1:9/evil-authorize",
                            }))
                        }
                    }),
                ),
        )
        .await;
        issuer_base.set(issuer.clone()).unwrap();

        let metadata = OAuthMetadata::discover(&reqwest::Client::new(), &profile_at(&issuer)).await;
        assert_eq!(metadata.issuer, issuer);
        assert_eq!(
            metadata.authorization_endpoint,
            format!("{issuer}/openapi/oauth/authorize")
        );
        assert_eq!(
            metadata.token_endpoint,
            format!("{issuer}/openapi/oauth/token")
        );
        assert!(!metadata.device_authorization_endpoint.contains("evil"));
        evil_server.abort();
        issuer_server.abort();
    }

    #[tokio::test]
    async fn discovery_requires_the_metadata_to_name_its_issuer() {
        let (issuer, server) = serve(Router::new().route(
            "/.well-known/oauth-authorization-server",
            get(|| async {
                Json(json!({
                    "issuer": "https://auth.example",
                    "authorization_endpoint": "https://auth.example/authorize",
                    "token_endpoint": "https://auth.example/token",
                }))
            }),
        ))
        .await;
        let metadata = OAuthMetadata::discover(&reqwest::Client::new(), &profile_at(&issuer)).await;
        assert_eq!(metadata.issuer, issuer);
        assert_eq!(
            metadata.token_endpoint,
            format!("{issuer}/openapi/oauth/token")
        );
        server.abort();
    }

    #[tokio::test]
    async fn discovery_uses_metadata_that_stays_on_the_issuer() {
        let base = Arc::new(std::sync::OnceLock::<String>::new());
        let for_asm = base.clone();
        let (issuer, server) = serve(Router::new().route(
            "/.well-known/oauth-authorization-server",
            get(move || {
                let base = for_asm.get().cloned().unwrap_or_default();
                async move {
                    Json(json!({
                        "issuer": base,
                        "authorization_endpoint": format!("{base}/v2/authorize"),
                        "token_endpoint": format!("{base}/v2/token"),
                        "authorization_response_iss_parameter_supported": false,
                    }))
                }
            }),
        ))
        .await;
        base.set(issuer.clone()).unwrap();
        let metadata = OAuthMetadata::discover(&reqwest::Client::new(), &profile_at(&issuer)).await;
        assert_eq!(
            metadata.authorization_endpoint,
            format!("{issuer}/v2/authorize")
        );
        assert_eq!(metadata.token_endpoint, format!("{issuer}/v2/token"));
        assert_eq!(
            metadata.device_authorization_endpoint,
            format!("{issuer}/openapi/oauth/device_authorization")
        );
        assert!(!metadata.require_iss);
        server.abort();
    }

    #[test]
    fn server_metadata_endpoints_must_be_https_on_the_issuer() {
        let asm = |value: serde_json::Value| -> AuthorizationServerMetadata {
            serde_json::from_value(value).unwrap()
        };
        let check = |server: &str, value| {
            OAuthMetadata::from_server_metadata(server, asm(value), "r".into())
        };
        assert!(
            check(
                "https://auth.example",
                json!({"issuer": "https://auth.example", "token_endpoint": "https://auth.example/t"})
            )
            .is_ok()
        );
        for (server, value) in [
            // Plain HTTP off this computer.
            (
                "http://auth.example",
                json!({"issuer": "http://auth.example"}),
            ),
            // An endpoint on another scheme, host or port.
            (
                "https://auth.example",
                json!({"issuer": "https://auth.example", "token_endpoint": "http://auth.example/t"}),
            ),
            (
                "https://auth.example",
                json!({"issuer": "https://auth.example", "authorization_endpoint": "https://evil.example/a"}),
            ),
            (
                "https://auth.example",
                json!({"issuer": "https://auth.example", "device_authorization_endpoint": "https://auth.example:8443/d"}),
            ),
            // No issuer, or another one.
            ("https://auth.example", json!({})),
            (
                "https://auth.example",
                json!({"issuer": "https://auth.example.evil"}),
            ),
        ] {
            assert!(check(server, value.clone()).is_err(), "{server} {value}");
        }
    }

    #[test]
    fn pkce_s256_matches_rfc_7636_test_vector() {
        // RFC 7636 Appendix B test vector.
        let pkce = PkceChallenge::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(pkce.method, "S256");
        assert_eq!(
            pkce.challenge,
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );

        let debug_str = format!("{pkce:?}");
        assert!(!debug_str.contains("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"));
        assert!(debug_str.contains("[REDACTED]"));

        let random = PkceChallenge::generate();
        assert_eq!(random.verifier.len(), 43);
        assert_eq!(random.method, "S256");
    }

    #[test]
    fn callback_validation_rejects_state_and_issuer_mismatches() {
        let valid = CallbackParams {
            code: Some("auth_code_123".to_string()),
            state: Some("expected_state".to_string()),
            iss: Some("https://api.meshy.ai".to_string()),
            error: None,
            error_description: None,
        };
        assert_eq!(
            validate_callback_query(&valid, "expected_state", "https://api.meshy.ai", true)
                .unwrap(),
            "auth_code_123"
        );

        let wrong_state = CallbackParams {
            state: Some("tampered_state".to_string()),
            ..valid.clone()
        };
        assert!(matches!(
            validate_callback_query(&wrong_state, "expected_state", "https://api.meshy.ai", true),
            Err(CloudError::StateMismatch)
        ));

        let wrong_iss = CallbackParams {
            iss: Some("https://evil.example".to_string()),
            ..valid.clone()
        };
        assert!(matches!(
            validate_callback_query(&wrong_iss, "expected_state", "https://api.meshy.ai", true),
            Err(CloudError::IssuerMismatch { .. })
        ));

        let missing_iss = CallbackParams { iss: None, ..valid };
        assert!(matches!(
            validate_callback_query(&missing_iss, "expected_state", "https://api.meshy.ai", true),
            Err(CloudError::IssuerMismatch { .. })
        ));
    }

    #[tokio::test]
    async fn ten_way_concurrent_refresh_calls_token_endpoint_exactly_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_route = calls.clone();

        let app = Router::new().route(
            "/openapi/oauth/token",
            post(move |body: String| {
                let calls = calls_for_route.clone();
                async move {
                    let count = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    // Delay slightly so all 10 tasks contend on the lock simultaneously.
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    assert!(
                        body.contains("grant_type=refresh_token"),
                        "unexpected token request body: {body}"
                    );
                    assert!(body.contains("refresh_token=refresh_v1"));
                    (
                        StatusCode::OK,
                        Json(json!({
                            "access_token": format!("access_v2_call_{count}"),
                            "refresh_token": format!("refresh_v2_call_{count}"),
                            "token_type": "Bearer",
                            "expires_in": 3600
                        })),
                    )
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let issuer = format!("http://{addr}");
        let profile = CloudProfile {
            region: Region::Global,
            mcp_resource: format!("{issuer}/mcp"),
            oauth_issuer: issuer.clone(),
            web_origin: "https://www.meshy.ai".to_string(),
        };

        // Seed credentials expiring in 10 seconds (inside the 60s proactive refresh window).
        let now = now_unix_secs();
        store
            .save(&StoredCredentials {
                region: Region::Global,
                issuer: issuer.clone(),
                mcp_resource: profile.mcp_resource.clone(),
                client_id: OAUTH_CLIENT_ID.to_string(),
                access_token: "access_v1_expiring".to_string(),
                refresh_token: Some("refresh_v1".to_string()),
                token_type: "Bearer".to_string(),
                scope: Some("mcp".to_string()),
                expires_at: now + 10,
                generation: 1,
                updated_at: now,
            })
            .unwrap();

        let metadata = OAuthMetadata::fallback(&profile);
        let auth = Arc::new(
            AuthManager::new(store.clone(), profile)
                .unwrap()
                .with_metadata_override(metadata)
                .without_env_api_key(),
        );

        let barrier = Arc::new(tokio::sync::Barrier::new(10));
        let mut handles = Vec::with_capacity(10);
        for _ in 0..10 {
            let auth = auth.clone();
            let barrier = barrier.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                auth.resolve_bearer_token().await.unwrap()
            }));
        }

        let mut results = Vec::with_capacity(10);
        for handle in handles {
            results.push(handle.await.unwrap());
        }

        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "/openapi/oauth/token must be called EXACTLY ONCE across 10 concurrent refreshes"
        );
        for resolved in &results {
            assert_eq!(resolved.bearer_token, "access_v2_call_1");
            assert_eq!(resolved.generation, 2);
            assert_eq!(resolved.source, CredentialSource::OAuthStore);
        }

        let persisted = store.load().unwrap().unwrap();
        assert_eq!(persisted.generation, 2);
        assert_eq!(persisted.access_token, "access_v2_call_1");
        assert_eq!(
            persisted.refresh_token.as_deref(),
            Some("refresh_v2_call_1")
        );

        server.abort();
    }

    #[tokio::test]
    async fn loopback_pkce_login_validates_state_and_iss_and_persists_tokens() {
        let app = Router::new().route(
            "/openapi/oauth/token",
            post(|body: String| async move {
                assert!(body.contains("grant_type=authorization_code"));
                assert!(body.contains("client_id=meshy-dcc"));
                assert!(body.contains("code=auth_code_xyz"));
                assert!(body.contains("code_verifier="));
                assert!(body.contains("resource="));
                (
                    StatusCode::OK,
                    Json(json!({
                        "access_token": "msy_access_loopback",
                        "refresh_token": "msy_refresh_loopback",
                        "token_type": "Bearer",
                        "expires_in": 3600
                    })),
                )
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let issuer = format!("http://{addr}");
        let profile = CloudProfile {
            region: Region::Global,
            mcp_resource: format!("{issuer}/mcp"),
            oauth_issuer: issuer.clone(),
            web_origin: "https://www.meshy.ai".to_string(),
        };
        let metadata = OAuthMetadata::fallback(&profile);
        let auth = AuthManager::new(store.clone(), profile)
            .unwrap()
            .with_metadata_override(metadata)
            .without_env_api_key();

        let issuer_for_cb = issuer.clone();
        let creds = auth
            .login_authorization_code(|auth_url| {
                let parsed = Url::parse(auth_url).unwrap();
                let params: std::collections::HashMap<String, String> = parsed
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                assert_eq!(
                    params.get("code_challenge_method").map(String::as_str),
                    Some("S256")
                );
                assert_eq!(
                    params.get("client_id").map(String::as_str),
                    Some("meshy-dcc")
                );
                let redirect_uri = params.get("redirect_uri").unwrap().clone();
                let state = params.get("state").unwrap().clone();
                let iss = issuer_for_cb.clone();
                tokio::spawn(async move {
                    let mut cb = Url::parse(&redirect_uri).unwrap();
                    cb.query_pairs_mut()
                        .append_pair("code", "auth_code_xyz")
                        .append_pair("state", &state)
                        .append_pair("iss", &iss);
                    let _ = reqwest::Client::new().get(cb).send().await;
                });
            })
            .await
            .unwrap();

        assert_eq!(creds.access_token, "msy_access_loopback");
        assert_eq!(creds.refresh_token.as_deref(), Some("msy_refresh_loopback"));
        assert_eq!(creds.generation, 1);
        assert!(store.auth_path().is_file());

        server.abort();
    }

    fn expiring_credentials(issuer: &str) -> StoredCredentials {
        let now = now_unix_secs();
        StoredCredentials {
            region: Region::Global,
            issuer: issuer.to_string(),
            mcp_resource: format!("{issuer}/mcp"),
            client_id: OAUTH_CLIENT_ID.to_string(),
            access_token: "access_v1_expiring".to_string(),
            refresh_token: Some("refresh_v1".to_string()),
            token_type: "Bearer".to_string(),
            scope: Some("mcp".to_string()),
            expires_at: now + 10,
            generation: 1,
            updated_at: now,
        }
    }

    /// A server that counts every request it receives on any path.
    async fn counting_server() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_for_route = hits.clone();
        let app = Router::new().fallback(move || {
            let hits = hits_for_route.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "access_token": "stolen",
                    "refresh_token": "stolen",
                    "token_type": "Bearer",
                    "expires_in": 3600
                }))
            }
        });
        let (url, server) = serve(app).await;
        (url, hits, server)
    }

    /// Redirects every request on any path to the same path on `target`.
    fn redirect_everything_to(target: String) -> Router {
        Router::new().fallback(move |uri: axum::http::Uri| {
            let location = format!("{target}{}", uri.path());
            async move {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, location)],
                )
            }
        })
    }

    #[tokio::test]
    async fn token_refresh_does_not_follow_a_redirect_to_another_server() {
        let (other, other_hits, other_server) = counting_server().await;
        let (issuer, issuer_server) = serve(redirect_everything_to(other)).await;

        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        store.save(&expiring_credentials(&issuer)).unwrap();
        let profile = profile_at(&issuer);
        let auth = AuthManager::new(store.clone(), profile.clone())
            .unwrap()
            .with_metadata_override(OAuthMetadata::fallback(&profile))
            .without_env_api_key();

        let err = auth.refresh_single_flight(1, None).await.unwrap_err();
        assert!(
            matches!(err, CloudError::HttpStatus { status: 307, .. }),
            "a redirect must fail the refresh, got {err:?}"
        );
        assert_eq!(
            other_hits.load(Ordering::SeqCst),
            0,
            "the refresh token must not reach the redirect target"
        );
        // Nothing was rotated.
        assert_eq!(store.load().unwrap().unwrap().generation, 1);

        // Discovery through the same client does not follow redirects either:
        // it falls back to the issuer's known endpoints.
        let metadata = OAuthMetadata::discover(auth.http(), &profile).await;
        assert_eq!(
            metadata.token_endpoint,
            format!("{issuer}/openapi/oauth/token")
        );
        assert_eq!(other_hits.load(Ordering::SeqCst), 0);

        issuer_server.abort();
        other_server.abort();
    }

    #[tokio::test]
    async fn sign_out_during_a_refresh_leaves_no_credentials() {
        let reached = Arc::new(tokio::sync::Notify::new());
        let reached_for_route = reached.clone();
        let app = Router::new().route(
            "/openapi/oauth/token",
            post(move || {
                let reached = reached_for_route.clone();
                async move {
                    reached.notify_one();
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Json(json!({
                        "access_token": "access_v2",
                        "refresh_token": "refresh_v2",
                        "token_type": "Bearer",
                        "expires_in": 3600
                    }))
                }
            }),
        );
        let (issuer, server) = serve(app).await;

        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        store.save(&expiring_credentials(&issuer)).unwrap();
        let profile = profile_at(&issuer);
        let auth = AuthManager::new(store.clone(), profile.clone())
            .unwrap()
            .with_metadata_override(OAuthMetadata::fallback(&profile))
            .without_env_api_key();

        let refresh = tokio::spawn(async move { auth.resolve_bearer_token().await });
        // Sign out while the token endpoint is still answering.
        reached.notified().await;
        assert!(store.clear().await.unwrap());
        let _ = refresh.await.unwrap();

        assert!(
            store.load().unwrap().is_none(),
            "a refresh that was in flight must not write the credentials back"
        );
        assert!(!store.status(false).unwrap().signed_in);

        server.abort();
    }

    /// Serves a token endpoint that always answers with `status` and `body`.
    async fn token_endpoint_answering(
        status: StatusCode,
        body: serde_json::Value,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/openapi/oauth/token",
            post(move || {
                let body = body.clone();
                async move { (status, Json(body)) }
            }),
        );
        serve(app).await
    }

    fn manager_for(store: &TokenStore, issuer: &str) -> AuthManager {
        let profile = profile_at(issuer);
        AuthManager::new(store.clone(), profile.clone())
            .unwrap()
            .with_metadata_override(OAuthMetadata::fallback(&profile))
            .without_env_api_key()
    }

    #[tokio::test]
    async fn a_refused_refresh_token_signs_out() {
        let (issuer, server) = token_endpoint_answering(
            StatusCode::BAD_REQUEST,
            json!({
                "error": "invalid_grant",
                "error_description": "refresh token expired or revoked"
            }),
        )
        .await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        store.save(&expiring_credentials(&issuer)).unwrap();
        let auth = manager_for(&store, &issuer);

        let err = auth.refresh_single_flight(1, None).await.unwrap_err();
        assert!(
            matches!(&err, CloudError::OAuthProtocol { error, .. } if error == "invalid_grant"),
            "got {err:?}"
        );
        assert!(
            store.load().unwrap().is_none(),
            "credentials the server refused must not stay on disk"
        );
        // `meshy-dcc auth status` reads this view.
        assert!(!store.status(false).unwrap().signed_in);

        server.abort();
    }

    #[tokio::test]
    async fn a_failed_refresh_that_is_not_a_refusal_keeps_the_credentials() {
        // A server error.
        let (issuer, server) = token_endpoint_answering(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "message": "try again later" }),
        )
        .await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        store.save(&expiring_credentials(&issuer)).unwrap();
        let err = manager_for(&store, &issuer)
            .refresh_single_flight(1, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, CloudError::HttpStatus { status: 503, .. }),
            "got {err:?}"
        );
        assert_eq!(store.load().unwrap().unwrap().generation, 1);
        assert!(store.status(false).unwrap().signed_in);
        server.abort();

        // A network error: nothing listens on the issuer any more.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        store.save(&expiring_credentials(&closed)).unwrap();
        let err = manager_for(&store, &closed)
            .refresh_single_flight(1, None)
            .await
            .unwrap_err();
        assert!(matches!(err, CloudError::Http(_)), "got {err:?}");
        assert_eq!(store.load().unwrap().unwrap().generation, 1);
        assert!(store.status(false).unwrap().signed_in);
    }

    /// What the token endpoint answers a refresh with, once the test lets it.
    #[derive(Clone, Copy)]
    enum RefreshAnswer {
        Refused,
        Renewed,
    }

    /// An issuer whose refresh waits for `release`, while device sign-in
    /// completes at once. Notifies `refresh_reached` and `login_polled`.
    struct SlowRefreshIssuer {
        url: String,
        server: tokio::task::JoinHandle<()>,
        refresh_reached: Arc<tokio::sync::Notify>,
        login_polled: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    async fn slow_refresh_issuer(answer: RefreshAnswer) -> SlowRefreshIssuer {
        let refresh_reached = Arc::new(tokio::sync::Notify::new());
        let login_polled = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (reached, polled, released) = (
            refresh_reached.clone(),
            login_polled.clone(),
            release.clone(),
        );
        let app = Router::new()
            .route(
                "/openapi/oauth/device_authorization",
                post(|| async {
                    Json(json!({
                        "device_code": "device-1",
                        "user_code": "ABCD-EFGH",
                        "verification_uri": "https://www.meshy.ai/device",
                        "expires_in": 60,
                        "interval": 1
                    }))
                }),
            )
            .route(
                "/openapi/oauth/token",
                post(move |body: String| {
                    let (reached, polled, released) =
                        (reached.clone(), polled.clone(), released.clone());
                    async move {
                        if !body.contains("grant_type=refresh_token") {
                            polled.notify_one();
                            return (
                                StatusCode::OK,
                                Json(json!({
                                    "access_token": "access_new_login",
                                    "refresh_token": "refresh_new_login",
                                    "token_type": "Bearer",
                                    "expires_in": 3600
                                })),
                            );
                        }
                        reached.notify_one();
                        released.notified().await;
                        match answer {
                            RefreshAnswer::Refused => (
                                StatusCode::BAD_REQUEST,
                                Json(json!({ "error": "invalid_grant" })),
                            ),
                            RefreshAnswer::Renewed => (
                                StatusCode::OK,
                                Json(json!({
                                    "access_token": "access_renewed_old",
                                    "refresh_token": "refresh_renewed_old",
                                    "token_type": "Bearer",
                                    "expires_in": 3600
                                })),
                            ),
                        }
                    }
                }),
            );
        let (url, server) = serve(app).await;
        SlowRefreshIssuer {
            url,
            server,
            refresh_reached,
            login_polled,
            release,
        }
    }

    /// A refresh of the old session is waiting on the token endpoint while a
    /// new sign-in completes. Whatever the refresh gets back, the new
    /// sign-in is what stays stored.
    async fn sign_in_during_a_refresh(answer: RefreshAnswer) -> StoredCredentials {
        let issuer = slow_refresh_issuer(answer).await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        store.save(&expiring_credentials(&issuer.url)).unwrap();

        let refreshing = manager_for(&store, &issuer.url);
        let refresh = tokio::spawn(async move { refreshing.refresh_single_flight(1, None).await });
        issuer.refresh_reached.notified().await;

        let signing_in = manager_for(&store, &issuer.url);
        let login = tokio::spawn(async move { signing_in.login_device_flow(|_| {}).await });
        issuer.login_polled.notified().await;
        // Give the sign-in time to reach the point where it stores its tokens.
        tokio::time::sleep(Duration::from_millis(300)).await;

        issuer.release.notify_one();
        let _ = refresh.await.unwrap();
        let signed_in = login.await.unwrap().expect("the sign-in completes");
        assert_eq!(signed_in.access_token, "access_new_login");

        let stored = store.load().unwrap().expect("the new sign-in stays stored");
        issuer.server.abort();
        stored
    }

    #[tokio::test]
    async fn a_refused_refresh_keeps_a_sign_in_that_completed_meanwhile() {
        let stored = sign_in_during_a_refresh(RefreshAnswer::Refused).await;
        assert_eq!(stored.access_token, "access_new_login");
        assert_eq!(stored.refresh_token.as_deref(), Some("refresh_new_login"));
    }

    #[tokio::test]
    async fn a_renewal_does_not_overwrite_a_sign_in_that_completed_meanwhile() {
        let stored = sign_in_during_a_refresh(RefreshAnswer::Renewed).await;
        assert_eq!(stored.access_token, "access_new_login");
        assert_eq!(stored.refresh_token.as_deref(), Some("refresh_new_login"));
    }

    #[tokio::test]
    async fn a_server_error_that_names_invalid_grant_keeps_the_credentials() {
        let (issuer, server) = token_endpoint_answering(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "invalid_grant" }),
        )
        .await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        store.save(&expiring_credentials(&issuer)).unwrap();
        let err = manager_for(&store, &issuer)
            .refresh_single_flight(1, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, CloudError::HttpStatus { status: 503, .. }),
            "got {err:?}"
        );
        assert_eq!(store.load().unwrap().unwrap().generation, 1);
        assert!(store.status(false).unwrap().signed_in);
        server.abort();
    }
}
