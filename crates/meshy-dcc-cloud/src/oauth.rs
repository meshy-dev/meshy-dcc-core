//! OAuth 2.1 client for `client_id = "meshy-dcc"`:
//! - RFC 9728 Protected Resource Metadata + RFC 8414 Authorization Server Metadata discovery
//! - Authorization Code + PKCE (`S256`) on ephemeral `127.0.0.1:0` `/callback`
//! - Strict `state` and RFC 9207 `iss` validation
//! - Device Authorization Grant fallback (`POST /openapi/oauth/device_authorization` + polling)
//! - Single-flight refresh lock (in-process mutex + `fs4` file lock + monotonic generation)
//!
//! The browser sign-in itself (loopback listener, callback, token exchange) is
//! [`AuthManager::start_link`] in [`crate::link`].

use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use url::Url;

use crate::link::{LinkOutcome, LinkParams, SETTLE_TIMEOUT};
use crate::profile::CloudProfile;
use crate::token_store::{
    CredentialSource, REFRESH_WINDOW_SECS, ReauthMarker, ResolvedCredential, StoredAuth,
    StoredCredentials, TokenStore, now_unix_secs,
};
use crate::{CloudError, ENV_MESHY_API_KEY, OAUTH_CLIENT_ID};

/// How long `meshy-dcc auth login` waits for the browser (as long as any
/// sign-in waits, [`crate::link::LINK_TTL`]).
const DEFAULT_AUTH_TIMEOUT: Duration = crate::link::LINK_TTL;
pub(crate) const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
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

/// Generate a cryptographically random URL-safe OAuth `state` nonce: 32
/// random bytes, 43 unpadded base64url characters (like the PKCE verifier).
#[must_use]
pub fn generate_state() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Whether `actual` is `expected`, comparing in constant time.
#[must_use]
pub fn state_matches(actual: Option<&str>, expected: &str) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    if actual.is_empty() || actual.len() != expected.len() {
        return false;
    }
    actual
        .bytes()
        .zip(expected.bytes())
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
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

/// Metadata discovered (and validated) earlier in this process, by issuer,
/// resource and website origin.
fn discovered() -> &'static parking_lot::Mutex<HashMap<String, OAuthMetadata>> {
    static DISCOVERED: OnceLock<parking_lot::Mutex<HashMap<String, OAuthMetadata>>> =
        OnceLock::new();
    DISCOVERED.get_or_init(Default::default)
}

fn discovery_key(profile: &CloudProfile) -> String {
    format!(
        "{}\n{}\n{}",
        profile.oauth_issuer.trim_end_matches('/'),
        profile.mcp_resource,
        profile.web_origin
    )
}

impl OAuthMetadata {
    /// Known default OAuth 2.1 endpoints derived from `profile`. Users sign
    /// in on the region's website (`<web_origin>/oauth/authorize`), except
    /// when only the issuer is overridden: that server's own sign-in page
    /// then, so a test or development issuer never sends the browser to the
    /// production website.
    #[must_use]
    pub fn fallback(profile: &CloudProfile) -> Self {
        let issuer = profile.oauth_issuer.trim_end_matches('/').to_string();
        let defaults = CloudProfile::for_region(profile.region);
        let authorization_endpoint =
            if issuer != defaults.oauth_issuer && profile.web_origin == defaults.web_origin {
                format!("{issuer}/openapi/oauth/authorize")
            } else {
                profile.authorize_page()
            };
        Self {
            authorization_endpoint,
            token_endpoint: format!("{issuer}/openapi/oauth/token"),
            device_authorization_endpoint: format!("{issuer}/openapi/oauth/device_authorization"),
            issuer,
            resource: profile.mcp_resource.clone(),
            require_iss: true,
        }
    }

    /// Metadata a previous [`Self::discover`] in this process found for
    /// `profile`, without asking the network.
    #[must_use]
    pub fn cached(profile: &CloudProfile) -> Option<Self> {
        discovered().lock().get(&discovery_key(profile)).cloned()
    }

    /// [`Self::cached`], else [`Self::fallback`]: never asks the network.
    #[must_use]
    pub fn cached_or_fallback(profile: &CloudProfile) -> Self {
        Self::cached(profile).unwrap_or_else(|| Self::fallback(profile))
    }

    /// Discover OAuth metadata via RFC 9728 -> RFC 8414, falling back cleanly to
    /// known endpoints if well-known metadata is unavailable.
    ///
    /// Discovered metadata is used only when it stays with the configured
    /// issuer: the authorization server must have the issuer's origin, its
    /// metadata must name that server as `issuer` (RFC 8414 §3.3), and every
    /// endpoint must be HTTPS (plain HTTP only on a loopback issuer) on the
    /// issuer's origin. The one exception is the authorization endpoint,
    /// which may also be the region's own website sign-in page
    /// (`<web_origin>/oauth/authorize`). Anything else falls back to the known
    /// endpoints, so a metadata document can never send the browser, the
    /// authorization code or the PKCE verifier to another server. Metadata
    /// that passes is remembered for [`Self::cached`].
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
            match Self::from_server_metadata(
                &auth_server,
                asm,
                resource.clone(),
                &fallback.authorization_endpoint,
            ) {
                Ok(metadata) => {
                    discovered()
                        .lock()
                        .insert(discovery_key(profile), metadata.clone());
                    return metadata;
                }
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
    /// `authorize_page` is the region's website sign-in page, the one
    /// authorization endpoint allowed off the issuer's origin.
    fn from_server_metadata(
        auth_server: &str,
        asm: AuthorizationServerMetadata,
        resource: String,
        authorize_page: &str,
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
        let authorization_endpoint =
            match asm.authorization_endpoint.filter(|v| !v.trim().is_empty()) {
                None => authorize_page.to_string(),
                Some(found) if found.trim_end_matches('/') == authorize_page => {
                    authorize_page.to_string()
                }
                Some(found) => endpoint(Some(found), "/openapi/oauth/authorize")?,
            };
        Ok(Self {
            authorization_endpoint,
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
        "http" => crate::profile::is_loopback_url(url.as_str()),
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

impl CallbackParams {
    /// Parse a raw query string. `None` when one of the parameters appears
    /// more than once: such a callback is never the authorization server's.
    #[must_use]
    pub fn from_query(query: &str) -> Option<Self> {
        let mut params = Self::default();
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            let slot = match key.as_ref() {
                "code" => &mut params.code,
                "state" => &mut params.state,
                "iss" => &mut params.iss,
                "error" => &mut params.error,
                "error_description" => &mut params.error_description,
                _ => continue,
            };
            if slot.is_some() {
                return None;
            }
            *slot = Some(value.into_owned());
        }
        Some(params)
    }
}

/// Validate OAuth 2.1 callback parameters in this order: `state` (constant
/// time), RFC 9207 `iss`, then `error` or `code`. A callback carrying `error`
/// is checked like any other first, as the authorization server sends
/// `state` and `iss` with it. `error=access_denied` is [`CloudError::AccessDenied`].
pub fn validate_callback_query(
    params: &CallbackParams,
    expected_state: &str,
    expected_issuer: &str,
    require_iss: bool,
) -> Result<String, CloudError> {
    if !state_matches(params.state.as_deref(), expected_state) {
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

    if let Some(error) = params.error.as_deref().filter(|s| !s.is_empty()) {
        if error == "access_denied" {
            return Err(CloudError::AccessDenied);
        }
        // The page's own wording never travels further: only a short code.
        let error: String = error
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(64)
            .collect();
        return Err(CloudError::OAuthProtocol {
            error,
            description: "the authorization server ended the sign-in".to_string(),
        });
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
pub(crate) struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default = "default_token_expires_in")]
    expires_in: u64,
    /// The Meshy user the tokens belong to (a string or a number).
    #[serde(default, deserialize_with = "optional_id")]
    user_id: Option<String>,
}

fn optional_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(
        match Option::<serde_json::Value>::deserialize(deserializer)? {
            Some(serde_json::Value::String(id)) if !id.is_empty() => Some(id),
            Some(serde_json::Value::Number(id)) => Some(id.to_string()),
            _ => None,
        },
    )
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
            .field("user_id", &self.user_id.as_ref().map(|_| "[REDACTED]"))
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
    record_failed_refresh: bool,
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
            .user_agent(format!("meshy-dcc/{}", env!("CARGO_PKG_VERSION")));
        let http = crate::proxy::ProxySettings::current().apply(http).build()?;
        Ok(Self {
            store,
            profile,
            http,
            client_id: OAUTH_CLIENT_ID.to_string(),
            metadata_override: None,
            allow_env_api_key: true,
            record_failed_refresh: true,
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

    /// Sign with the stored Meshy sign-in when there is one, and with
    /// `MESHY_API_KEY` only without one. Other callers keep the key first.
    #[must_use]
    pub fn preferring_sign_in(self) -> Self {
        if self
            .store
            .status(false)
            .is_ok_and(|status| status.signed_in)
        {
            self.without_env_api_key()
        } else {
            self
        }
    }

    /// Do not mark the stored sign-in when renewing it fails: for a caller
    /// that only looks at the account, whose failure must not make the status
    /// views ask for a new sign-in. A refusal of the refresh token is still
    /// stored, as it is final.
    #[must_use]
    pub fn without_recording_failed_refresh(mut self) -> Self {
        self.record_failed_refresh = false;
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

    /// The OAuth client identifier this manager signs in as.
    #[must_use]
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// The metadata for a new sign-in: the test override, the metadata
    /// discovery already found in this process, or the known endpoints.
    /// Never asks the network.
    #[must_use]
    pub fn metadata_without_discovery(&self) -> OAuthMetadata {
        self.metadata_override
            .clone()
            .unwrap_or_else(|| OAuthMetadata::cached_or_fallback(&self.profile))
    }

    /// Build the browser authorization URL for Authorization Code + PKCE.
    pub fn build_authorize_url(
        &self,
        metadata: &OAuthMetadata,
        params: &LinkParams,
    ) -> Result<String, CloudError> {
        let mut url =
            Url::parse(&metadata.authorization_endpoint).map_err(|err| CloudError::InvalidUrl {
                url: metadata.authorization_endpoint.clone(),
                reason: err.to_string(),
            })?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &params.redirect_uri)
            .append_pair("code_challenge", &params.code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &params.state)
            .append_pair("resource", &metadata.resource);
        Ok(url.to_string())
    }

    /// Run Authorization Code + PKCE (`S256`) using an ephemeral loopback
    /// `127.0.0.1:0` `/callback` listener ([`Self::start_link`]), waiting up
    /// to the auth timeout for the browser.
    pub async fn login_authorization_code<F>(
        &self,
        on_authorize_url: F,
    ) -> Result<StoredCredentials, CloudError>
    where
        F: FnOnce(&str),
    {
        let metadata = self.resolve_metadata().await;
        let (tx, rx) = oneshot::channel::<LinkOutcome>();
        let session = self
            .start_link(metadata.clone(), self.auth_timeout, move |outcome| {
                let _ = tx.send(outcome);
            })
            .await?;
        let authorize_url = self.build_authorize_url(&metadata, session.params())?;
        on_authorize_url(&authorize_url);

        // The session reports an outcome within its TTL plus the time a
        // late exchange may take; the bound only guards against a bug there.
        let outcome = tokio::time::timeout(self.auth_timeout + SETTLE_TIMEOUT, rx).await;
        drop(session);
        match outcome {
            Ok(Ok(LinkOutcome::SignedIn(creds))) => Ok(*creds),
            Ok(Ok(LinkOutcome::AccessDenied)) => Err(CloudError::AccessDenied),
            Ok(Ok(LinkOutcome::ExchangeFailed(err))) => Err(err),
            Ok(Ok(LinkOutcome::Expired | LinkOutcome::Cancelled) | Err(_)) | Err(_) => {
                Err(CloudError::AuthorizationTimeout)
            }
        }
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
                retry_after: None,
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
                retry_after: None,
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
                    issuer: None,
                    session: crate::token_store::session_of_api_key(trimmed),
                });
            }
        }

        let creds = self.load_signed_in()?;
        let now = now_unix_secs();
        if !creds.is_expiring_within(REFRESH_WINDOW_SECS, now) {
            return Ok(ResolvedCredential::from_stored(creds));
        }

        let refreshed = self.refresh_single_flight(creds.generation, None).await?;
        Ok(ResolvedCredential::from_stored(refreshed))
    }

    /// The stored credentials, or why there are none usable.
    fn load_signed_in(&self) -> Result<StoredCredentials, CloudError> {
        match self.store.load()? {
            Some(StoredAuth::Credentials(creds)) => Ok(creds),
            Some(StoredAuth::ReauthRequired(_)) => Err(CloudError::ReauthRequired),
            None => Err(CloudError::NotSignedIn),
        }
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

        // The marker first: it carries a newer generation but no token, so
        // the generation check below would take it for a finished refresh.
        let current = self.load_signed_in()?;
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

        // No discovery while holding the lock: it would stall every sign-in
        // and import on this machine behind two slow requests.
        let token_endpoint = self.token_endpoint_for(&current);
        let token_resp = self
            .exchange_form(
                &token_endpoint,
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
            // the stored session can never be renewed: replace it with the
            // reauth marker (no token kept), which every status view shows
            // as signed out and the website as "reconnect". Other failures
            // (network, 429, 5xx, redirects) keep the credentials.
            Err(CloudError::OAuthProtocol { error, .. }) if error == "invalid_grant" => {
                // Replace only the credentials the server refused, in case a
                // writer that does not take the lock replaced them meanwhile.
                let unchanged = matches!(
                    self.store.load()?,
                    Some(StoredAuth::Credentials(stored))
                        if stored.generation == current.generation
                            && stored.refresh_token.as_deref() == Some(refresh_token.as_str())
                );
                if unchanged {
                    let marker = ReauthMarker {
                        reauth_required: true,
                        region: current.region,
                        user_id: current.user_id,
                        generation: current.generation.saturating_add(1),
                    };
                    self.store.save_marker_locked(&marker, &lock)?;
                }
                return Err(CloudError::ReauthRequired);
            }
            Err(err) => {
                if self.record_failed_refresh {
                    self.record_refresh_failure(&current, &refresh_token, &lock);
                }
                return Err(err);
            }
        };

        let refreshed_at = now_unix_secs();
        let sign_in_name = current.sign_in_name();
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
            user_id: token_resp.user_id.or(current.user_id),
            token_endpoint: Some(token_endpoint),
            // A refresh is the same sign-in. Credentials stored without a
            // name (by an earlier release) get one now: later refreshes are
            // then not taken for new sign-ins.
            sign_in_id: Some(sign_in_name),
            refresh_failed_at: None,
        };
        self.store.save(&updated)?;
        Ok(updated)
    }

    /// Mark the stored credentials as ones whose refresh failed, so the
    /// status views can tell the account cannot make calls now; the tokens
    /// stay for the next refresh to try again. Marks only the credentials
    /// the refresh was for, in case a writer that does not take the lock
    /// replaced them meanwhile, and keeps their generation and update time
    /// (a refresh in waiting, or a sign-in check, takes either for a new
    /// token). Best effort: the refresh error matters more than this write.
    fn record_refresh_failure(
        &self,
        refreshed: &StoredCredentials,
        refresh_token: &str,
        lock: &crate::token_store::RefreshLockGuard,
    ) {
        let Ok(Some(StoredAuth::Credentials(mut stored))) = self.store.load() else {
            return;
        };
        if stored.generation != refreshed.generation
            || stored.refresh_token.as_deref() != Some(refresh_token)
        {
            return;
        }
        stored.refresh_failed_at = Some(now_unix_secs());
        if let Err(err) = self.store.save_locked(&stored, lock) {
            tracing::warn!(error = %err, "could not record the failed token refresh");
        }
    }

    /// Store the tokens of a sign-in that just completed.
    ///
    /// Takes the refresh lock for the write only (not while the user signs
    /// in), so a refresh in flight finishes first and cannot overwrite or
    /// delete the new credentials afterwards.
    pub(crate) async fn save_sign_in(
        &self,
        metadata: OAuthMetadata,
        token_resp: TokenEndpointResponse,
    ) -> Result<StoredCredentials, CloudError> {
        let _lock = self.store.acquire_refresh_lock().await?;
        self.write_sign_in(metadata, token_resp)
    }

    /// [`Self::save_sign_in`], unless `superseded` says once the lock is held
    /// that a newer sign-in replaced this one: then nothing is written and
    /// the answer is `None`.
    pub(crate) async fn save_sign_in_unless(
        &self,
        metadata: OAuthMetadata,
        token_resp: TokenEndpointResponse,
        superseded: impl FnOnce() -> bool,
    ) -> Result<Option<StoredCredentials>, CloudError> {
        let _lock = self.store.acquire_refresh_lock().await?;
        if superseded() {
            return Ok(None);
        }
        self.write_sign_in(metadata, token_resp).map(Some)
    }

    /// Write a completed sign-in. The caller holds the refresh lock.
    fn write_sign_in(
        &self,
        metadata: OAuthMetadata,
        token_resp: TokenEndpointResponse,
    ) -> Result<StoredCredentials, CloudError> {
        let now = now_unix_secs();
        // Credentials or the reauth marker: either way the generation only
        // ever grows.
        let next_gen = self
            .store
            .load()
            .ok()
            .flatten()
            .map_or(1, |prev| prev.generation().saturating_add(1));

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
            user_id: token_resp.user_id,
            token_endpoint: Some(metadata.token_endpoint),
            sign_in_id: Some(uuid::Uuid::new_v4().simple().to_string()),
            refresh_failed_at: None,
        };
        self.store.save(&creds)?;
        Ok(creds)
    }

    /// Where to refresh `creds`: the test override, the token endpoint the
    /// sign-in stored with them (when it is on the issuer's origin, as
    /// discovery requires), or the issuer's known token endpoint. Never asks
    /// the network.
    fn token_endpoint_for(&self, creds: &StoredCredentials) -> String {
        if let Some(ref meta) = self.metadata_override {
            return meta.token_endpoint.clone();
        }
        let issuer = creds.issuer.trim_end_matches('/');
        creds
            .token_endpoint
            .clone()
            .filter(|endpoint| same_origin(endpoint, issuer))
            .unwrap_or_else(|| format!("{issuer}/openapi/oauth/token"))
    }

    pub(crate) async fn exchange_form(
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
        let retry_after = (status == reqwest::StatusCode::TOO_MANY_REQUESTS)
            .then(|| crate::short_retry_after(resp.headers()))
            .flatten();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let secrets = pairs
                .iter()
                .filter(|(name, _)| !matches!(*name, "grant_type" | "client_id" | "resource"))
                .map(|(_, value)| *value);
            let text = crate::without_secrets(&text, secrets);
            // OAuth errors are 4xx answers (RFC 6749 §5.2). A 5xx is a server
            // fault whatever its body says, so it never reads as a refusal
            // that would sign the user out. A 429 keeps its status too: rate
            // limiting is temporary whatever error code it carries.
            if status.is_client_error()
                && status != reqwest::StatusCode::TOO_MANY_REQUESTS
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
                retry_after,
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

/// The error for a 3xx answer, which the client never follows.
pub(crate) fn redirect_refused(endpoint: &str, status: reqwest::StatusCode) -> CloudError {
    CloudError::HttpStatus {
        endpoint: endpoint.to_string(),
        status: status.as_u16(),
        message: "redirect refused: OAuth and Hosted MCP endpoints must answer directly"
            .to_string(),
        retry_after: None,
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::json;
    use tokio::net::TcpListener;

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
            web_origin: "https://web.example.test".to_string(),
        }
    }

    #[test]
    fn the_fallback_sign_in_page_follows_an_overridden_issuer() {
        let page = |profile: &CloudProfile| OAuthMetadata::fallback(profile).authorization_endpoint;
        let production = CloudProfile::for_region(Region::Cn);
        assert_eq!(page(&production), "https://meshy.cn/oauth/authorize");

        let mut issuer_only = production.clone();
        issuer_only.oauth_issuer = "https://auth.example.test".to_string();
        assert_eq!(
            page(&issuer_only),
            "https://auth.example.test/openapi/oauth/authorize"
        );

        let mut both = issuer_only;
        both.web_origin = "https://web.example.test".to_string();
        assert_eq!(page(&both), "https://web.example.test/oauth/authorize");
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
        // The fallback sends the browser to the region's website.
        assert_eq!(
            metadata.authorization_endpoint,
            "https://web.example.test/oauth/authorize"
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
            OAuthMetadata::from_server_metadata(
                server,
                asm(value),
                "r".into(),
                "https://www.meshy.ai/oauth/authorize",
            )
        };
        // The region's own website sign-in page is the one authorization
        // endpoint allowed off the issuer's origin.
        assert_eq!(
            check(
                "https://auth.example",
                json!({"issuer": "https://auth.example", "authorization_endpoint": "https://www.meshy.ai/oauth/authorize"})
            )
            .unwrap()
            .authorization_endpoint,
            "https://www.meshy.ai/oauth/authorize"
        );
        for other_page in [
            "https://www.meshy.ai/oauth/authorize/x",
            "https://www.meshy.ai/other/authorize",
            "https://www.meshy.ai.evil/oauth/authorize",
            "http://www.meshy.ai/oauth/authorize",
            "https://meshy.ai/oauth/authorize",
        ] {
            assert!(
                check(
                    "https://auth.example",
                    json!({"issuer": "https://auth.example", "authorization_endpoint": other_page})
                )
                .is_err(),
                "{other_page}"
            );
        }
        // The website page is no token endpoint.
        assert!(
            check(
                "https://auth.example",
                json!({"issuer": "https://auth.example", "token_endpoint": "https://www.meshy.ai/oauth/authorize"})
            )
            .is_err()
        );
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

        let missing_iss = CallbackParams {
            iss: None,
            ..valid.clone()
        };
        assert!(matches!(
            validate_callback_query(&missing_iss, "expected_state", "https://api.meshy.ai", true),
            Err(CloudError::IssuerMismatch { .. })
        ));

        // An error is checked like any other callback: state, then iss.
        let denied = CallbackParams {
            code: None,
            error: Some("access_denied".to_string()),
            error_description: Some("<script>LEAK</script>".to_string()),
            ..valid.clone()
        };
        assert!(matches!(
            validate_callback_query(&denied, "expected_state", "https://api.meshy.ai", true),
            Err(CloudError::AccessDenied)
        ));
        assert!(matches!(
            validate_callback_query(
                &CallbackParams {
                    state: Some("tampered_state".to_string()),
                    ..denied.clone()
                },
                "expected_state",
                "https://api.meshy.ai",
                true
            ),
            Err(CloudError::StateMismatch)
        ));
        assert!(matches!(
            validate_callback_query(
                &CallbackParams {
                    iss: Some("https://evil.example".to_string()),
                    ..denied.clone()
                },
                "expected_state",
                "https://api.meshy.ai",
                true
            ),
            Err(CloudError::IssuerMismatch { .. })
        ));
        let other_error = CallbackParams {
            error: Some("server_error<b>".to_string()),
            ..denied
        };
        match validate_callback_query(&other_error, "expected_state", "https://api.meshy.ai", true)
        {
            Err(CloudError::OAuthProtocol { error, description }) => {
                assert_eq!(error, "server_errorb");
                assert!(!description.contains("LEAK"));
            }
            other => panic!("expected an OAuth error, got {other:?}"),
        }

        // A prefix or an empty state never matches.
        assert!(!state_matches(Some("expected"), "expected_state"));
        assert!(!state_matches(Some(""), ""));
        assert!(!state_matches(None, "expected_state"));
        assert!(state_matches(Some("expected_state"), "expected_state"));

        // A parameter sent twice is never the authorization server's.
        assert!(CallbackParams::from_query("code=a&state=s&iss=i").is_some());
        assert!(CallbackParams::from_query("code=a&state=s&state=t").is_none());
        assert!(CallbackParams::from_query("code=a&code=b&state=s").is_none());
    }

    #[test]
    fn state_is_32_random_bytes() {
        let state = generate_state();
        assert_eq!(state.len(), 43);
        assert!(
            state
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_ne!(state, generate_state());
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
            web_origin: "https://web.example.test".to_string(),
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
                user_id: None,
                token_endpoint: None,
                sign_in_id: None,
                refresh_failed_at: None,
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

        let persisted = store.load_credentials().unwrap().unwrap();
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
                        "expires_in": 3600,
                        "user_id": 4242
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
            web_origin: "https://web.example.test".to_string(),
        };
        let metadata = OAuthMetadata::fallback(&profile);
        let auth = AuthManager::new(store.clone(), profile)
            .unwrap()
            .with_metadata_override(metadata)
            .without_env_api_key();

        let issuer_for_cb = issuer.clone();
        let (page_tx, page_rx) = oneshot::channel::<(u16, u16, String)>();
        let creds = auth
            .login_authorization_code(move |auth_url| {
                let parsed = Url::parse(auth_url).unwrap();
                assert!(
                    auth_url.starts_with("https://web.example.test/oauth/authorize?"),
                    "{auth_url}"
                );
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
                assert_eq!(state.len(), 43);
                let iss = issuer_for_cb.clone();
                tokio::spawn(async move {
                    let client = reqwest::Client::builder().no_proxy().build().unwrap();
                    // Another state first: refused, and the sign-in keeps waiting.
                    let mut wrong = Url::parse(&redirect_uri).unwrap();
                    wrong
                        .query_pairs_mut()
                        .append_pair("code", "attacker_code")
                        .append_pair("state", "not-the-state")
                        .append_pair("iss", &iss);
                    let refused = client.get(wrong).send().await.unwrap().status().as_u16();

                    let mut cb = Url::parse(&redirect_uri).unwrap();
                    cb.query_pairs_mut()
                        .append_pair("code", "auth_code_xyz")
                        .append_pair("state", &state)
                        .append_pair("iss", &iss);
                    let resp = client.get(cb).send().await.unwrap();
                    let status = resp.status().as_u16();
                    let _ = page_tx.send((refused, status, resp.text().await.unwrap()));
                });
            })
            .await
            .unwrap();

        assert_eq!(creds.access_token, "msy_access_loopback");
        assert_eq!(creds.refresh_token.as_deref(), Some("msy_refresh_loopback"));
        assert_eq!(creds.user_id.as_deref(), Some("4242"));
        assert_eq!(creds.generation, 1);
        assert!(store.auth_path().is_file());

        let (refused, status, page) = page_rx.await.unwrap();
        assert_eq!(refused, 400);
        assert_eq!(status, 200);
        assert!(page.contains("<title>Meshy DCC</title>"), "{page}");
        assert!(page.contains("Meshy account connected"), "{page}");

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
            user_id: Some("user-1".to_string()),
            token_endpoint: None,
            sign_in_id: None,
            refresh_failed_at: None,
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
        assert_eq!(store.load().unwrap().unwrap().generation(), 1);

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

    /// A refresh keeps the sign-in; every sign-in names a new one, also
    /// after signing out, when the generations start over.
    #[tokio::test]
    async fn a_refresh_keeps_the_sign_in_and_a_sign_in_replaces_it() {
        let (issuer, server) = token_endpoint_answering(
            StatusCode::OK,
            json!({
                "access_token": "access_v2",
                "refresh_token": "refresh_v2",
                "token_type": "Bearer",
                "expires_in": 3600
            }),
        )
        .await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let auth = manager_for(&store, &issuer);
        let sign_in = || async {
            let tokens: TokenEndpointResponse = serde_json::from_value(json!({
                "access_token": "access_v1",
                "refresh_token": "refresh_v1",
                "expires_in": 10
            }))
            .unwrap();
            auth.save_sign_in(OAuthMetadata::fallback(&profile_at(&issuer)), tokens)
                .await
                .unwrap()
        };

        let first = sign_in().await;
        let seen = store.sign_in();
        assert!(first.sign_in_id.is_some());
        assert!(seen.replaced(&crate::token_store::SignIn::SignedOut));

        let refreshed = auth.refresh_single_flight(1, None).await.unwrap();
        assert_eq!(refreshed.access_token, "access_v2");
        assert_eq!(refreshed.generation, 2);
        assert_eq!(refreshed.sign_in_id, first.sign_in_id);
        assert!(!store.sign_in().replaced(&seen), "a refresh is no sign-in");

        let second = sign_in().await;
        assert_eq!(second.generation, 3);
        assert_ne!(second.sign_in_id, first.sign_in_id);
        assert!(store.sign_in().replaced(&seen));

        // Signed out and in again: the generation starts over at 1, the
        // sign-in is still a new one.
        let seen = store.sign_in();
        assert!(store.clear().await.unwrap());
        let third = sign_in().await;
        assert_eq!(third.generation, 1);
        assert_eq!(first.generation, 1);
        assert_ne!(third.sign_in_id, first.sign_in_id);
        assert_ne!(third.sign_in_id, second.sign_in_id);
        assert!(store.sign_in().replaced(&seen));

        // Credentials stored without a name (by an earlier release) get one
        // at their next refresh and keep it: later refreshes are not taken
        // for new sign-ins.
        let mut unnamed = third.clone();
        unnamed.sign_in_id = None;
        store.save(&unnamed).unwrap();
        let named = auth
            .refresh_single_flight(unnamed.generation, None)
            .await
            .unwrap();
        assert!(named.sign_in_id.is_some());
        let seen = store.sign_in();
        let again = auth
            .refresh_single_flight(named.generation, None)
            .await
            .unwrap();
        assert_eq!(again.sign_in_id, named.sign_in_id);
        assert!(!store.sign_in().replaced(&seen), "a refresh is no sign-in");

        server.abort();
    }

    #[tokio::test]
    async fn a_refused_refresh_token_leaves_the_reauth_marker() {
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
        assert!(matches!(err, CloudError::ReauthRequired), "got {err:?}");
        // The file stays, as the marker: no token kept, generation still grows.
        match store.load().unwrap() {
            Some(StoredAuth::ReauthRequired(marker)) => {
                assert!(marker.reauth_required);
                assert_eq!(marker.region, Region::Global);
                assert_eq!(marker.user_id.as_deref(), Some("user-1"));
                assert_eq!(marker.generation, 2);
            }
            other => panic!("expected the reauth marker, got {other:?}"),
        }
        let raw = std::fs::read_to_string(store.auth_path()).unwrap();
        assert!(
            !raw.contains("access_v1") && !raw.contains("refresh_v1"),
            "{raw}"
        );
        // `meshy-dcc auth status` reads this view.
        let status = store.status(false).unwrap();
        assert!(!status.signed_in);
        assert!(status.reauth_required);

        // The marker answers at once: no bearer, no refresh request.
        assert!(matches!(
            auth.resolve_bearer_token().await,
            Err(CloudError::ReauthRequired)
        ));
        // Even for a caller that saw an older generation: the marker is no
        // finished refresh.
        assert!(matches!(
            auth.refresh_single_flight(1, None).await,
            Err(CloudError::ReauthRequired)
        ));

        // Signing in again replaces it, the generation still growing.
        let tokens: TokenEndpointResponse = serde_json::from_value(json!({
            "access_token": "access_again",
            "refresh_token": "refresh_again",
            "expires_in": 3600,
            "user_id": "user-1"
        }))
        .unwrap();
        let creds = auth
            .save_sign_in(OAuthMetadata::fallback(&profile_at(&issuer)), tokens)
            .await
            .unwrap();
        assert_eq!(creds.generation, 3);
        assert!(store.status(false).unwrap().signed_in);
        assert!(!store.status(false).unwrap().reauth_required);

        server.abort();
    }

    #[tokio::test]
    async fn a_rate_limited_refresh_keeps_its_status_and_the_credentials() {
        let (issuer, server) = token_endpoint_answering(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": "temporarily_unavailable" }),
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
            matches!(err, CloudError::HttpStatus { status: 429, .. }),
            "got {err:?}"
        );
        assert_eq!(store.load().unwrap().unwrap().generation(), 1);
        server.abort();
    }

    /// A refresh holds the lock every sign-in and import on this machine
    /// waits for, so it never asks for discovery: it uses the token endpoint
    /// the sign-in stored, else the issuer's known one, and stores the one it
    /// used.
    #[tokio::test]
    async fn a_refresh_uses_the_stored_token_endpoint_without_discovery() {
        let well_known = Arc::new(AtomicUsize::new(0));
        let base = Arc::new(std::sync::OnceLock::<String>::new());
        let (hits, for_asm) = (well_known.clone(), base.clone());
        let tokens = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let (seen_v2, seen_known) = (tokens.clone(), tokens.clone());
        let renewed = || {
            Json(json!({
                "access_token": "access_v2",
                "token_type": "Bearer",
                "expires_in": 3600,
            }))
        };
        let app = Router::new()
            .route(
                "/.well-known/oauth-authorization-server",
                get(move || {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let base = for_asm.get().cloned().unwrap_or_default();
                    async move {
                        Json(json!({
                            "issuer": base,
                            "token_endpoint": format!("{base}/v2/token"),
                        }))
                    }
                }),
            )
            .route(
                "/v2/token",
                post(move || {
                    seen_v2.lock().push("/v2/token".to_string());
                    async move { renewed() }
                }),
            )
            .route(
                "/openapi/oauth/token",
                post(move || {
                    seen_known.lock().push("/openapi/oauth/token".to_string());
                    async move { renewed() }
                }),
            );
        let (issuer, server) = serve(app).await;
        base.set(issuer.clone()).unwrap();
        let profile = profile_at(&issuer);
        let fresh_manager = |store: &TokenStore| {
            AuthManager::new(store.clone(), profile.clone())
                .unwrap()
                .without_env_api_key()
        };

        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let refresh_with = |endpoint: Option<String>| {
            let mut creds = expiring_credentials(&issuer);
            creds.token_endpoint = endpoint;
            store.save(&creds).unwrap();
            let manager = fresh_manager(&store);
            async move { manager.refresh_single_flight(1, None).await.unwrap() }
        };

        // Stored without one: the known endpoint, which is then stored.
        let refreshed = refresh_with(None).await;
        assert_eq!(*tokens.lock(), ["/openapi/oauth/token"]);
        let known = format!("{issuer}/openapi/oauth/token");
        assert_eq!(refreshed.token_endpoint.as_deref(), Some(known.as_str()));

        // The endpoint the sign-in stored.
        let v2 = format!("{issuer}/v2/token");
        let refreshed = refresh_with(Some(v2.clone())).await;
        assert_eq!(*tokens.lock(), ["/openapi/oauth/token", "/v2/token"]);
        assert_eq!(refreshed.token_endpoint.as_deref(), Some(v2.as_str()));

        // One on another origin is not used.
        refresh_with(Some("https://elsewhere.example.test/token".to_string())).await;
        assert_eq!(
            *tokens.lock(),
            ["/openapi/oauth/token", "/v2/token", "/openapi/oauth/token"]
        );
        assert_eq!(well_known.load(Ordering::SeqCst), 0);
        // A refresh answer without a user ID keeps the stored one.
        assert_eq!(
            store
                .load_credentials()
                .unwrap()
                .unwrap()
                .user_id
                .as_deref(),
            Some("user-1")
        );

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
        assert_eq!(store.load().unwrap().unwrap().generation(), 1);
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
        assert_eq!(store.load().unwrap().unwrap().generation(), 1);
        assert!(store.status(false).unwrap().signed_in);
    }

    /// A refresh that fails without a refusal keeps the tokens for the next
    /// try and records the failure, which the status views show as "sign in
    /// again"; a later refresh that succeeds clears it.
    #[tokio::test]
    async fn a_failed_refresh_is_recorded_until_one_succeeds() {
        let answer = Arc::new(parking_lot::Mutex::new(StatusCode::SERVICE_UNAVAILABLE));
        let current = answer.clone();
        let app = Router::new().route(
            "/openapi/oauth/token",
            post(move || {
                let status = *current.lock();
                async move {
                    if status == StatusCode::OK {
                        (
                            status,
                            Json(json!({
                                "access_token": "access_v2",
                                "token_type": "Bearer",
                                "expires_in": 3600
                            })),
                        )
                    } else {
                        (status, Json(json!({ "message": "try again later" })))
                    }
                }
            }),
        );
        let (issuer, server) = serve(app).await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let before = expiring_credentials(&issuer);
        store.save(&before).unwrap();
        let auth = manager_for(&store, &issuer);
        assert!(!before.needs_sign_in(now_unix_secs()));

        auth.refresh_single_flight(1, None).await.unwrap_err();
        let failed = store.load_credentials().unwrap().unwrap();
        let failed_at = failed.refresh_failed_at.expect("the failure is recorded");
        assert!(failed_at >= before.updated_at);
        // Only the record changed: the same tokens, generation and update
        // time, so no waiting refresh or sign-in check takes it for new
        // tokens.
        assert_eq!(
            StoredCredentials {
                refresh_failed_at: None,
                ..failed.clone()
            },
            before
        );
        assert!(failed.needs_sign_in(now_unix_secs()));
        let status = store.status(false).unwrap();
        assert!(status.signed_in && status.refresh_failed && !status.reauth_required);
        let raw = std::fs::read_to_string(store.auth_path()).unwrap();
        assert!(raw.contains("\"refresh_failed_at\""), "{raw}");

        // The next call tries again; the failure stays while it fails.
        auth.refresh_single_flight(1, None).await.unwrap_err();
        assert!(store.status(false).unwrap().refresh_failed);

        *answer.lock() = StatusCode::OK;
        let renewed = auth.refresh_single_flight(1, None).await.unwrap();
        assert_eq!(renewed.access_token, "access_v2");
        assert_eq!(renewed.refresh_failed_at, None);
        assert!(!renewed.needs_sign_in(now_unix_secs()));
        let status = store.status(false).unwrap();
        assert!(status.signed_in && !status.refresh_failed);
        let raw = std::fs::read_to_string(store.auth_path()).unwrap();
        assert!(!raw.contains("refresh_failed_at"), "{raw}");

        server.abort();
    }

    /// A caller that only looks at the account leaves the file as it was, so
    /// the status views do not ask for a new sign-in because of it.
    #[tokio::test]
    async fn a_failed_refresh_can_go_unrecorded() {
        let (issuer, server) = token_endpoint_answering(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "message": "try again later" }),
        )
        .await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        store.save(&expiring_credentials(&issuer)).unwrap();
        let before = std::fs::read(store.auth_path()).unwrap();
        manager_for(&store, &issuer)
            .without_recording_failed_refresh()
            .refresh_single_flight(1, None)
            .await
            .unwrap_err();
        assert_eq!(std::fs::read(store.auth_path()).unwrap(), before);
        server.abort();
    }

    /// A sign-in clears a recorded refresh failure.
    #[tokio::test]
    async fn a_sign_in_clears_a_failed_refresh() {
        let (issuer, server) = token_endpoint_answering(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "message": "try again later" }),
        )
        .await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        store.save(&expiring_credentials(&issuer)).unwrap();
        let auth = manager_for(&store, &issuer);
        auth.refresh_single_flight(1, None).await.unwrap_err();
        assert!(store.status(false).unwrap().refresh_failed);

        let tokens: TokenEndpointResponse = serde_json::from_value(json!({
            "access_token": "access_again",
            "refresh_token": "refresh_again",
            "expires_in": 3600
        }))
        .unwrap();
        let creds = auth
            .save_sign_in(OAuthMetadata::fallback(&profile_at(&issuer)), tokens)
            .await
            .unwrap();
        assert_eq!(creds.refresh_failed_at, None);
        assert!(!store.status(false).unwrap().refresh_failed);
        server.abort();
    }

    /// What the token endpoint answers a refresh with, once the test lets it.
    #[derive(Clone, Copy)]
    enum RefreshAnswer {
        Refused,
        Renewed,
        Failed,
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
                            RefreshAnswer::Failed => (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({ "message": "try again later" })),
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

        let stored = store
            .load_credentials()
            .unwrap()
            .expect("the new sign-in stays stored");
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
    async fn a_failed_refresh_leaves_a_sign_in_that_completed_meanwhile_unmarked() {
        let stored = sign_in_during_a_refresh(RefreshAnswer::Failed).await;
        assert_eq!(stored.access_token, "access_new_login");
        assert_eq!(stored.refresh_failed_at, None);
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
        assert_eq!(store.load().unwrap().unwrap().generation(), 1);
        assert!(store.status(false).unwrap().signed_in);
        server.abort();
    }
}
