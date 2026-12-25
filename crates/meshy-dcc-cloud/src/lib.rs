//! First-party OAuth 2.1 client, single-flight credential store, and stateless
//! Hosted MCP client for Meshy DCC Core.
//!
//! Security guarantees:
//! - Public OAuth 2.1 client (`client_id = "meshy-dcc"`) with PKCE `S256`,
//!   strict `state` + RFC 9207 `iss` validation, and loopback `127.0.0.1:0`
//!   callback listener (plus Device Authorization Grant fallback).
//! - Single-flight refresh serialized with both an in-process `tokio::sync::Mutex`
//!   and a cross-process `fs4` OS file lock + monotonic `generation` counter to
//!   prevent concurrent refresh-token replay.
//! - Redacted `Debug` implementations on all credential and token types so secrets
//!   are never emitted to logs, telemetry, or bug reports.
//! - With the `asset-transfer` feature, allowlisted Meshy CDN asset download with
//!   SHA-256 and safe archive staging ([`asset`]), shared by every import path.

#[cfg(feature = "asset-transfer")]
pub mod asset;
pub use meshy_dcc_models::import_params;
pub mod link;
pub mod mcp;
pub mod oauth;
pub mod page_frame;
pub mod page_language;
pub mod profile;
mod proxy;
#[cfg(feature = "asset-transfer")]
pub mod redeem;
#[cfg(test)]
mod test_logs;
pub use meshy_dcc_models::textures;
pub mod token_store;

pub use link::{LINK_TTL, LinkOutcome, LinkParams, LinkSession};
pub use mcp::{DownloadModelResult, HostedMcpClient, MeshyAccount, TOOL_ERROR_CODE};
pub use oauth::{
    AuthManager, CallbackParams, DevicePrompt, OAuthMetadata, PkceChallenge,
    validate_callback_query,
};
pub use page_language::PageLanguage;
pub use profile::{
    CDN_ALLOWED_HOSTS, CloudProfile, ENV_MCP_URL, ENV_OAUTH_ISSUER, ENV_REDEEM_URL, ENV_WEB_ORIGIN,
    RedeemUrl, Region, dcc_type_to_consumer, validate_meshy_cdn_url,
};
pub use token_store::{
    AuthStatus, CredentialSource, LocalAccount, ReauthMarker, ResolvedCredential, SignIn,
    StoredAuth, StoredCredentials, TokenStore,
};

/// First-party public OAuth 2.1 client identifier for Meshy DCC Core.
pub const OAUTH_CLIENT_ID: &str = "meshy-dcc";

/// The longest `Retry-After` of a rate limit that is waited for.
const MAX_RETRY_AFTER_SECS: u64 = 10;

/// The wait a rate-limited answer names in `Retry-After`: whole seconds from
/// 1 to 10. Anything else (a date, a fraction, out of range, missing) names
/// no wait.
pub(crate) fn short_retry_after(headers: &http::HeaderMap) -> Option<std::time::Duration> {
    let raw = headers
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>()
        .ok()
        .filter(|secs| (1..=MAX_RETRY_AFTER_SECS).contains(secs))
        .map(std::time::Duration::from_secs)
}

/// `text`, an answer that goes into an error, without the secrets the request
/// carried: a server may repeat them.
pub(crate) fn without_secrets<'a>(
    text: &str,
    secrets: impl IntoIterator<Item = &'a str>,
) -> String {
    secrets
        .into_iter()
        .filter(|secret| !secret.is_empty())
        .fold(text.to_string(), |text, secret| {
            text.replace(secret, "[REDACTED]")
        })
}

/// Optional environment variable for API key authentication in CI/automation.
pub const ENV_MESHY_API_KEY: &str = "MESHY_API_KEY";

/// Errors produced by Meshy DCC cloud authentication and Hosted MCP calls.
#[derive(Debug, thiserror::Error)]
pub enum CloudError {
    #[error("invalid region '{0}'; expected 'global' or 'cn'")]
    InvalidRegion(String),

    #[error("invalid URL '{url}': {reason}")]
    InvalidUrl { url: String, reason: String },

    #[error("{0}")]
    InvalidAssetFilter(String),

    #[error("URL host is not in the Meshy CDN allowlist: {0}")]
    DisallowedCdnUrl(String),

    #[error("not signed in; run `meshy-dcc auth login` or set MESHY_API_KEY")]
    NotSignedIn,

    #[error("stored credentials have no refresh token; run `meshy-dcc auth login`")]
    MissingRefreshToken,

    #[error("Meshy no longer accepts this sign-in; run `meshy-dcc auth login` to sign in again")]
    ReauthRequired,

    #[error("the Meshy account changed; try again")]
    AccountChanged,

    #[error("OAuth callback state mismatch")]
    StateMismatch,

    #[error("OAuth callback issuer mismatch: expected '{expected}', got '{actual}'")]
    IssuerMismatch { expected: String, actual: String },

    #[error("OAuth authorization error ({error}): {description}")]
    OAuthProtocol { error: String, description: String },

    #[error("OAuth authorization timed out")]
    AuthorizationTimeout,

    #[error("OAuth device authorization expired; please start login again")]
    DeviceCodeExpired,

    #[error("OAuth authorization was denied by the user")]
    AccessDenied,

    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("HTTP status {status} from {endpoint}: {message}")]
    HttpStatus {
        endpoint: String,
        status: u16,
        message: String,
        /// For a 429, the wait its `Retry-After` names when that is 1 to 10
        /// whole seconds.
        retry_after: Option<std::time::Duration>,
    },

    #[error("Hosted MCP error ({code}): {message}")]
    McpRpc { code: i64, message: String },

    #[error("invalid response from {endpoint}: {message}")]
    InvalidResponse { endpoint: String, message: String },

    #[error("credential store I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("credential serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

impl CloudError {
    /// Whether Hosted MCP answered that the caller has no such task. Another
    /// account's task, and one only the API can read, get the same answer.
    #[must_use]
    pub fn is_task_not_found(&self) -> bool {
        matches!(
            self,
            Self::McpRpc { code, message }
                if *code == TOOL_ERROR_CODE && message.starts_with("Task not found")
        )
    }
}
