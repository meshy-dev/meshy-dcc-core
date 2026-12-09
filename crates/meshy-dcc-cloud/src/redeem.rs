//! Import tickets: the website's opaque, short-lived handle for one model
//! download (`mdt_` + 43 base64url characters).
//!
//! Core exchanges a ticket for the signed CDN URL at
//! `POST {issuer}/openapi/dcc/v1/import-tickets/redeem` (or at
//! `MESHY_DCC_REDEEM_URL`), with the local `meshy-dcc` OAuth credentials
//! (never `MESHY_API_KEY`). Meshy hands the URL back only when the signed-in
//! user owns the ticket in the same region, so a ticket on its own is worth
//! nothing.
//!
//! The ticket names no format: the request sends the formats the target
//! connector imports, in its order of preference, and Meshy answers with the
//! one it chose and whether the file carries animation.
//!
//! Every outcome maps to one [`RedeemFailure`] with a fixed message: nothing
//! from the server's answer or the HTTP client reaches the caller.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::CloudError;
use crate::import_params::is_format;
use crate::mcp::should_refresh_on_401;
use crate::oauth::AuthManager;
pub use crate::profile::REDEEM_PATH;
use crate::profile::{CloudProfile, RedeemUrl, is_loopback_url};
use crate::token_store::{LocalAccount, ResolvedCredential, StoredAuth, TokenStore};

/// Most formats a redeem request sends.
pub const MAX_REDEEM_FORMATS: usize = 16;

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
    /// The format Meshy chose, one of those the request sent. For a zip, the
    /// format of the model file inside.
    pub format: String,
    /// Whether the file carries animation.
    pub animation: bool,
    pub file_name: String,
    pub url_expires_at: String,
}

impl fmt::Debug for RedeemedAsset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedeemedAsset")
            .field("url", &"[REDACTED]")
            .field("format", &self.format)
            .field("animation", &self.animation)
            .field("file_name", &self.file_name)
            .field("url_expires_at", &self.url_expires_at)
            .finish()
    }
}

/// Why Meshy would not hand over the download (`download_not_allowed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadRefusal {
    /// This month's download quota is used up.
    QuotaExhausted,
    /// A paywall blocks the download.
    Paywall,
    /// Moderation refused the model, or it was taken down.
    Moderation,
    /// The model was deleted, or is no longer accessible.
    NotFound,
    /// Community download rate limit.
    RateLimited,
    /// No reason, or one this core does not know.
    Other,
}

impl DownloadRefusal {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QuotaExhausted => "quota_exhausted",
            Self::Paywall => "paywall",
            Self::Moderation => "moderation",
            Self::NotFound => "not_found",
            Self::RateLimited => "rate_limited",
            Self::Other => "other",
        }
    }

    fn from_answer(reason: Option<&Value>) -> Self {
        match reason.and_then(Value::as_str) {
            Some("quota_exhausted") => Self::QuotaExhausted,
            Some("paywall") => Self::Paywall,
            Some("moderation") => Self::Moderation,
            Some("not_found") => Self::NotFound,
            Some("rate_limited") => Self::RateLimited,
            _ => Self::Other,
        }
    }
}

/// Why a ticket gave no download URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedeemFailure {
    /// No usable sign-in: none, the reauth marker, a refused refresh token,
    /// or still 401 after a refresh.
    ReauthRequired,
    /// The signed-in account (or region) is not the ticket's.
    AccountMismatch,
    /// The ticket does not exist or expired.
    TicketExpired,
    /// The model cannot be downloaded in any of the formats the request sent.
    NoCommonFormat {
        /// The formats the model can be downloaded in, when Meshy said.
        available_formats: Option<Vec<String>>,
    },
    /// Meshy refused the download when the ticket was redeemed: final.
    DownloadNotAllowed {
        reason: DownloadRefusal,
        /// How long a rate limit still lasts, when Meshy said.
        retry_after_ms: Option<u64>,
    },
    /// Temporary: rate limiting, a server error, the network, or an answer
    /// that is not the agreed JSON.
    Unavailable,
    /// Anything that retrying will not fix: a refused ticket or formats, a
    /// token that is not `meshy-dcc`'s, an unexpected answer (a format that
    /// was not asked for included), credential file I/O.
    Internal,
}

impl RedeemFailure {
    /// The job error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ReauthRequired => "account_reauth_required",
            Self::AccountMismatch => "account_mismatch",
            Self::TicketExpired => "ticket_expired",
            Self::NoCommonFormat { .. } => "no_common_format",
            Self::DownloadNotAllowed { .. } => "download_not_allowed",
            Self::Unavailable => "download_failed",
            Self::Internal => "internal_error",
        }
    }

    /// Whether the website may retry with a new ticket.
    #[must_use]
    pub const fn retryable(&self) -> bool {
        matches!(self, Self::TicketExpired | Self::Unavailable)
    }

    /// Fixed English wording for the job message.
    #[must_use]
    pub const fn message(&self) -> &'static str {
        match self {
            Self::ReauthRequired => {
                "the Meshy account sign-in of Meshy DCC is no longer valid; connect the account again"
            }
            Self::AccountMismatch => {
                "the Meshy account signed in to Meshy DCC is not the one that sent this model"
            }
            Self::TicketExpired => "the import ticket expired; send the model again",
            Self::NoCommonFormat { .. } => {
                "Meshy has no format of this model that the connector imports"
            }
            Self::DownloadNotAllowed { .. } => "Meshy does not allow downloading this model now",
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

/// Whether `formats` may go in a redeem request: 1 to
/// [`MAX_REDEEM_FORMATS`] distinct lowercase formats, none of them `zip`.
#[must_use]
pub fn are_redeem_formats(formats: &[String]) -> bool {
    (1..=MAX_REDEEM_FORMATS).contains(&formats.len())
        && formats
            .iter()
            .enumerate()
            .all(|(i, format)| is_redeem_format(format) && !formats[..i].contains(format))
}

fn is_redeem_format(format: &str) -> bool {
    is_format(format) && format != "zip" && !format.bytes().any(|b| b.is_ascii_uppercase())
}

/// The formats of a refusal's `available_formats`: its valid entries, trimmed
/// and lowercased, without repeats, at most [`MAX_REDEEM_FORMATS`]; none when
/// it is not a list or has no valid entry.
fn available_formats(value: Option<&Value>) -> Option<Vec<String>> {
    let mut formats: Vec<String> = Vec::new();
    for format in value?.as_array()?.iter().filter_map(Value::as_str) {
        let format = format.trim().to_ascii_lowercase();
        if is_redeem_format(&format) && !formats.contains(&format) {
            formats.push(format);
        }
    }
    formats.truncate(MAX_REDEEM_FORMATS);
    (!formats.is_empty()).then_some(formats)
}

/// Meshy refusing the download, read from the answer's `code`: final,
/// whatever the status.
fn download_refusal(answer: Option<&Value>) -> Option<RedeemFailure> {
    let answer = answer?;
    (answer.get("code").and_then(Value::as_str) == Some("download_not_allowed")).then(|| {
        RedeemFailure::DownloadNotAllowed {
            reason: DownloadRefusal::from_answer(answer.get("reason")),
            retry_after_ms: answer
                .get("retry_after_ms")
                .and_then(Value::as_u64)
                .filter(|ms| *ms > 0),
        }
    })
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

    /// Exchange `ticket` for its download URL, in one of `formats` (the
    /// target connector's, in its order of preference).
    fn redeem<'a>(&'a self, ticket: &'a str, formats: &'a [String]) -> RedeemFuture<'a>;
}

/// The real [`TicketRedeemer`]: redeems with the `meshy-dcc` credentials in
/// `store`, at the issuer those credentials came from or at the
/// [`RedeemUrl`] it was given.
#[derive(Debug, Clone)]
pub struct MeshyTicketRedeemer {
    store: TokenStore,
    redeem_url: Option<RedeemUrl>,
}

impl MeshyTicketRedeemer {
    #[must_use]
    pub fn new(store: TokenStore) -> Self {
        Self {
            store,
            redeem_url: None,
        }
    }

    /// Redeem at `url` instead of the issuer's endpoint. The credentials,
    /// and so every sign-in and refresh, stay the issuer's.
    #[must_use]
    pub fn with_redeem_url(mut self, url: Option<RedeemUrl>) -> Self {
        self.redeem_url = url;
        self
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

    async fn redeem_ticket(
        &self,
        ticket: &str,
        formats: &[String],
    ) -> Result<RedeemedAsset, RedeemFailure> {
        // Meshy refuses a malformed list as `invalid_formats`: never send one.
        if !are_redeem_formats(formats) {
            return Err(RedeemFailure::Internal);
        }
        let auth = self.auth()?;
        let mut credential = auth.resolve_bearer_token().await.map_err(refresh_failure)?;
        let mut refreshed_after_401 = false;
        let mut waited_for_rate_limit = false;
        loop {
            let endpoint = match &self.redeem_url {
                Some(url) => url.as_str().to_string(),
                None => redeem_endpoint(&credential)?,
            };
            let resp = auth
                .http()
                .post(&endpoint)
                .bearer_auth(&credential.bearer_token)
                .header(http::header::ACCEPT, "application/json")
                .json(&serde_json::json!({ "ticket": ticket, "formats": formats }))
                .send()
                .await
                .map_err(|_| RedeemFailure::Unavailable)?;
            let status = resp.status();
            // Only a 200 hands over the file; another success status is an
            // unexpected answer (below).
            if status == http::StatusCode::OK {
                let body = read_answer(resp).await.ok_or(RedeemFailure::Unavailable)?;
                let answer = serde_json::from_slice::<Value>(&body)
                    .map_err(|_| RedeemFailure::Unavailable)?;
                if let Some(refusal) = download_refusal(Some(&answer)) {
                    return Err(refusal);
                }
                // Only a `ready` answer hands over the file; any other is
                // not the agreed answer, whatever else it holds.
                if answer.get("status").and_then(Value::as_str) != Some("ready") {
                    return Err(RedeemFailure::Unavailable);
                }
                let asset = serde_json::from_value::<RedeemedAsset>(answer)
                    .map_err(|_| RedeemFailure::Unavailable)?;
                // Meshy picks one of the formats asked for.
                if !formats.contains(&asset.format) {
                    return Err(RedeemFailure::Internal);
                }
                return Ok(asset);
            }
            let challenge = resp
                .headers()
                .get(http::header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let rate_limit_wait = retry_after_secs(resp.headers());
            let answer = read_answer(resp)
                .await
                .and_then(|body| serde_json::from_slice::<Value>(&body).ok());
            if let Some(refusal) = download_refusal(answer.as_ref()) {
                return Err(refusal);
            }
            let field = |key: &str| answer.as_ref().and_then(|answer| answer.get(key));
            let code = field("code").and_then(Value::as_str);
            match status.as_u16() {
                401 => {
                    if refreshed_after_401 || !should_refresh_on_401(challenge.as_deref()) {
                        return Err(RedeemFailure::ReauthRequired);
                    }
                    refreshed_after_401 = true;
                    // The refreshed credentials may be a new sign-in (another
                    // account or region): their issuer is the one to ask,
                    // unless a redeem address is configured.
                    let refreshed = auth
                        .refresh_single_flight(
                            credential.generation,
                            Some(&credential.bearer_token),
                        )
                        .await
                        .map_err(refresh_failure)?;
                    credential = ResolvedCredential::from_stored(refreshed);
                }
                429 => match rate_limit_wait {
                    Some(secs) if !waited_for_rate_limit => {
                        waited_for_rate_limit = true;
                        tokio::time::sleep(Duration::from_secs(secs)).await;
                    }
                    _ => return Err(RedeemFailure::Unavailable),
                },
                400 | 403 | 404 | 422 => {
                    return Err(match (status.as_u16(), code) {
                        (403, Some("ticket_account_mismatch")) => RedeemFailure::AccountMismatch,
                        (404, Some("ticket_not_found")) => RedeemFailure::TicketExpired,
                        (422, Some("no_common_format")) => RedeemFailure::NoCommonFormat {
                            available_formats: available_formats(field("available_formats")),
                        },
                        // 400 invalid_ticket or invalid_formats, 403
                        // client_not_allowed and any answer that is not the
                        // agreed one.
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

    fn redeem<'a>(&'a self, ticket: &'a str, formats: &'a [String]) -> RedeemFuture<'a> {
        Box::pin(async move {
            let outcome = self.redeem_ticket(ticket, formats).await;
            if let Err(failure) = &outcome {
                tracing::info!(code = failure.code(), "import ticket not redeemed");
            }
            outcome
        })
    }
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
