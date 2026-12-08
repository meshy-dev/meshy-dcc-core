//! Import tickets: the website's opaque, short-lived handle for one model
//! download (`mdt_` + 43 base64url characters).
//!
//! Core exchanges a ticket for the signed CDN URL at
//! `POST {issuer}/openapi/dcc/v1/import-tickets/redeem`, with the local
//! `meshy-dcc` OAuth credentials (never `MESHY_API_KEY`). Meshy hands the URL
//! back only when the signed-in user owns the ticket in the same region, so a
//! ticket on its own is worth nothing.
//!
//! Every outcome maps to one [`RedeemFailure`] with a fixed message: nothing
//! from the server's answer or the HTTP client reaches the caller.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::Deserialize;

use crate::CloudError;
use crate::mcp::should_refresh_on_401;
use crate::oauth::AuthManager;
use crate::profile::{CloudProfile, is_loopback_url};
use crate::token_store::{LocalAccount, ResolvedCredential, StoredAuth, TokenStore};

/// Path of the redeem endpoint under the credentials' issuer.
pub const REDEEM_PATH: &str = "/openapi/dcc/v1/import-tickets/redeem";

/// The longest `Retry-After` a rate-limited redeem waits for, once.
const MAX_RETRY_AFTER_SECS: u64 = 10;

/// The most an answer may hold. The agreed ones are a few hundred bytes; a
/// larger one is something else in the way and is not read.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

/// What a redeemed ticket points at.
///
/// The custom [`fmt::Debug`] implementation redacts `url`.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct RedeemedAsset {
    /// Signed download URL (valid for an hour). Still subject to the CDN
    /// allowlist and public-address checks of the downloader.
    pub url: String,
    pub format: String,
    pub file_name: String,
    pub url_expires_at: String,
}

impl fmt::Debug for RedeemedAsset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedeemedAsset")
            .field("url", &"[REDACTED]")
            .field("format", &self.format)
            .field("file_name", &self.file_name)
            .field("url_expires_at", &self.url_expires_at)
            .finish()
    }
}

/// Why a ticket gave no download URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedeemFailure {
    /// No usable sign-in: none, the reauth marker, a refused refresh token,
    /// or still 401 after a refresh.
    ReauthRequired,
    /// The signed-in account (or region) is not the ticket's.
    AccountMismatch,
    /// The ticket does not exist or expired.
    TicketExpired,
    /// Temporary: rate limiting, a server error, the network, or an answer
    /// that is not the agreed JSON.
    Unavailable,
    /// Anything that retrying will not fix: a refused ticket format, a token
    /// that is not `meshy-dcc`'s, an unexpected answer, credential file I/O.
    Internal,
}

impl RedeemFailure {
    /// The job error code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::ReauthRequired => "account_reauth_required",
            Self::AccountMismatch => "account_mismatch",
            Self::TicketExpired => "ticket_expired",
            Self::Unavailable => "download_failed",
            Self::Internal => "internal_error",
        }
    }

    /// Whether the website may retry with a new ticket.
    #[must_use]
    pub const fn retryable(self) -> bool {
        matches!(self, Self::TicketExpired | Self::Unavailable)
    }

    /// Fixed English wording for the job message.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::ReauthRequired => {
                "the Meshy account sign-in of Meshy DCC is no longer valid; connect the account again"
            }
            Self::AccountMismatch => {
                "the Meshy account signed in to Meshy DCC is not the one that sent this model"
            }
            Self::TicketExpired => "the import ticket expired; send the model again",
            Self::Unavailable => "the Meshy service could not exchange the import ticket",
            Self::Internal => "Meshy DCC could not exchange the import ticket",
        }
    }
}

impl fmt::Display for RedeemFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

/// A future returned by [`TicketRedeemer::redeem`].
pub type RedeemFuture<'a> =
    Pin<Box<dyn Future<Output = Result<RedeemedAsset, RedeemFailure>> + Send + 'a>>;

/// Exchanges import tickets for download URLs; a trait so the import service
/// can run against a test double.
pub trait TicketRedeemer: Send + Sync {
    /// The local sign-in, read from the credential file only: no network, no
    /// refresh, no lock.
    fn local_account(&self) -> LocalAccount;

    /// Exchange `ticket` for its download URL.
    fn redeem<'a>(&'a self, ticket: &'a str) -> RedeemFuture<'a>;
}

/// The real [`TicketRedeemer`]: redeems with the `meshy-dcc` credentials in
/// `store`, at the issuer those credentials came from.
#[derive(Debug, Clone)]
pub struct MeshyTicketRedeemer {
    store: TokenStore,
}

impl MeshyTicketRedeemer {
    #[must_use]
    pub fn new(store: TokenStore) -> Self {
        Self { store }
    }

    /// An [`AuthManager`] for the stored credentials (never an API key).
    fn auth(&self) -> Result<AuthManager, RedeemFailure> {
        let stored = match self.store.load() {
            Ok(Some(StoredAuth::Credentials(creds))) => creds,
            Ok(Some(StoredAuth::ReauthRequired(_)) | None) => {
                return Err(RedeemFailure::ReauthRequired);
            }
            Err(_) => return Err(RedeemFailure::Internal),
        };
        let mut profile = CloudProfile::for_region(stored.region);
        profile.oauth_issuer = stored.issuer;
        profile.mcp_resource = stored.mcp_resource;
        AuthManager::new(self.store.clone(), profile)
            .map(AuthManager::without_env_api_key)
            .map_err(|_| RedeemFailure::Internal)
    }

    async fn redeem_ticket(&self, ticket: &str) -> Result<RedeemedAsset, RedeemFailure> {
        let auth = self.auth()?;
        let mut credential = auth.resolve_bearer_token().await.map_err(refresh_failure)?;
        let mut refreshed_after_401 = false;
        let mut waited_for_rate_limit = false;
        loop {
            let endpoint = redeem_endpoint(&credential)?;
            let resp = auth
                .http()
                .post(&endpoint)
                .bearer_auth(&credential.bearer_token)
                .header(http::header::ACCEPT, "application/json")
                .json(&serde_json::json!({ "ticket": ticket }))
                .send()
                .await
                .map_err(|_| RedeemFailure::Unavailable)?;
            let status = resp.status();
            if status.is_success() {
                let body = read_answer(resp).await.ok_or(RedeemFailure::Unavailable)?;
                return serde_json::from_slice::<RedeemedAsset>(&body)
                    .map_err(|_| RedeemFailure::Unavailable);
            }
            match status.as_u16() {
                401 => {
                    let challenge = resp
                        .headers()
                        .get(http::header::WWW_AUTHENTICATE)
                        .and_then(|v| v.to_str().ok());
                    if refreshed_after_401 || !should_refresh_on_401(challenge) {
                        return Err(RedeemFailure::ReauthRequired);
                    }
                    refreshed_after_401 = true;
                    // The refreshed credentials may be a new sign-in (another
                    // account or region): their issuer is the one to ask.
                    let refreshed = auth
                        .refresh_single_flight(
                            credential.generation,
                            Some(&credential.bearer_token),
                        )
                        .await
                        .map_err(refresh_failure)?;
                    credential = ResolvedCredential::from_stored(refreshed);
                }
                429 => {
                    let wait = retry_after_secs(resp.headers());
                    match wait {
                        Some(secs) if !waited_for_rate_limit => {
                            waited_for_rate_limit = true;
                            tokio::time::sleep(Duration::from_secs(secs)).await;
                        }
                        _ => return Err(RedeemFailure::Unavailable),
                    }
                }
                400 | 403 | 404 => {
                    let code = read_answer(resp)
                        .await
                        .and_then(|body| serde_json::from_slice::<ErrorBody>(&body).ok())
                        .and_then(|body| body.code);
                    return Err(match (status.as_u16(), code.as_deref()) {
                        (403, Some("ticket_account_mismatch")) => RedeemFailure::AccountMismatch,
                        (404, Some("ticket_not_found")) => RedeemFailure::TicketExpired,
                        // 400 invalid_ticket, 403 client_not_allowed and any
                        // answer that is not the agreed one.
                        _ => RedeemFailure::Internal,
                    });
                }
                // A redirect is never followed: it is a proxy or portal in
                // the way, as is a gateway error.
                300..=399 | 500..=599 => return Err(RedeemFailure::Unavailable),
                _ => return Err(RedeemFailure::Internal),
            }
        }
    }
}

impl TicketRedeemer for MeshyTicketRedeemer {
    fn local_account(&self) -> LocalAccount {
        self.store.local_account()
    }

    fn redeem<'a>(&'a self, ticket: &'a str) -> RedeemFuture<'a> {
        Box::pin(async move {
            let outcome = self.redeem_ticket(ticket).await;
            if let Err(failure) = &outcome {
                tracing::info!(code = failure.code(), "import ticket not redeemed");
            }
            outcome
        })
    }
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    code: Option<String>,
}

/// The redeem endpoint of the credentials' issuer: HTTPS, or plain HTTP only
/// on a loopback test issuer.
fn redeem_endpoint(credential: &ResolvedCredential) -> Result<String, RedeemFailure> {
    let issuer = credential
        .issuer
        .as_deref()
        .ok_or(RedeemFailure::Internal)?
        .trim_end_matches('/');
    let url = url::Url::parse(issuer).map_err(|_| RedeemFailure::Internal)?;
    let allowed = match url.scheme() {
        "https" => url.host().is_some(),
        "http" => is_loopback_url(issuer),
        _ => false,
    };
    if !allowed
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(RedeemFailure::Internal);
    }
    Ok(format!("{issuer}{REDEEM_PATH}"))
}

/// The body of `resp`, or `None` when it is larger than [`MAX_ANSWER_BYTES`]
/// or cannot be read.
async fn read_answer(mut resp: reqwest::Response) -> Option<Vec<u8>> {
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_ANSWER_BYTES as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_ANSWER_BYTES {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

/// `Retry-After` as whole seconds from 1 to 10; anything else (a date, a
/// fraction, out of range, missing) means "do not wait".
fn retry_after_secs(headers: &http::HeaderMap) -> Option<u64> {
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
}

/// How a failed token refresh (or a missing sign-in) ends the redeem.
fn refresh_failure(err: CloudError) -> RedeemFailure {
    match err {
        CloudError::NotSignedIn | CloudError::MissingRefreshToken | CloudError::ReauthRequired => {
            RedeemFailure::ReauthRequired
        }
        CloudError::OAuthProtocol { error, .. } => match error.as_str() {
            "invalid_grant" => RedeemFailure::ReauthRequired,
            "temporarily_unavailable" => RedeemFailure::Unavailable,
            _ => RedeemFailure::Internal,
        },
        CloudError::HttpStatus { status, .. }
            if status == 429 || (300..400).contains(&status) || status >= 500 =>
        {
            RedeemFailure::Unavailable
        }
        CloudError::Http(_) | CloudError::InvalidResponse { .. } => RedeemFailure::Unavailable,
        _ => RedeemFailure::Internal,
    }
}

#[cfg(test)]
#[path = "redeem_tests.rs"]
mod tests;
