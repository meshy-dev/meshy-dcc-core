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
//! one it chose and whether the file carries animation, and may say whether
//! it holds a skeleton and name its animations.
//!
//! A redeem asks once. Meshy may answer that it is still preparing the file
//! (converting it, exporting its animation) and when to ask again; the
//! import job asks again, with the same ticket and formats, and tries again
//! after a temporary failure.
//!
//! Every outcome maps to one [`RedeemFailure`] with a fixed message: nothing
//! from the server's answer or the HTTP client reaches the caller.

use std::fmt;
use std::future::Future;
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::CloudError;
use crate::import_params::{AnimationNames, is_format};
use crate::mcp::should_refresh_on_401;
use crate::oauth::AuthManager;
pub use crate::profile::REDEEM_PATH;
use crate::profile::{CloudProfile, RedeemUrl, is_loopback_url};
use crate::token_store::{
    REFRESH_WINDOW_SECS, ResolvedCredential, SignIn, StoredAuth, TokenStore, now_unix_secs,
};

/// Most formats a redeem request sends.
pub const MAX_REDEEM_FORMATS: usize = 16;

/// How long one redeem request may take. Meshy holds a request up to about
/// 20 seconds while it prepares the file.
pub const REDEEM_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// The `retry_after_ms` of a `preparing` answer that is waited for; any
/// other value, or none, waits [`DEFAULT_PREPARING_WAIT`].
const PREPARING_WAIT_MS: RangeInclusive<u64> = 1000..=10_000;

/// The wait before asking again about a file Meshy is preparing, when it
/// names no usable one.
const DEFAULT_PREPARING_WAIT: Duration = Duration::from_secs(2);

/// The most an answer may hold. The agreed ones are a few hundred bytes; a
/// larger one is something else in the way and is not read.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

/// What a redeemed ticket points at.
///
/// The custom [`fmt::Debug`] implementation redacts `url` and the names of
/// the animations.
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
    /// Whether the file holds a mesh skinned to a skeleton, when Meshy said.
    #[serde(default, deserialize_with = "or_none")]
    pub skeletal: Option<bool>,
    /// The names of the file's animations, empty when it has none; `None`
    /// when Meshy did not say.
    #[serde(default, deserialize_with = "or_none")]
    pub animation_names: Option<AnimationNames>,
    pub file_name: String,
    pub url_expires_at: String,
}

impl fmt::Debug for RedeemedAsset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedeemedAsset")
            .field("url", &"[REDACTED]")
            .field("format", &self.format)
            .field("animation", &self.animation)
            .field("skeletal", &self.skeletal)
            .field("animation_names", &self.animation_names)
            .field("file_name", &self.file_name)
            .field("url_expires_at", &self.url_expires_at)
            .finish()
    }
}

/// A value the import goes on without: `None` when it is not what was agreed.
fn or_none<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).ok())
}

/// What Meshy answered a redeem with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedeemAnswer {
    /// The file is ready.
    Ready(RedeemedAsset),
    /// Meshy is still preparing the file (converting it, exporting its
    /// animation): ask again, with the same ticket and formats, after
    /// `retry_after`.
    Preparing { retry_after: Duration },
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
    /// No credentials on this computer: Meshy was not asked.
    NotLinked,
    /// The sign-in is no longer valid: the reauth marker, no refresh token
    /// when one is needed, a refused refresh token, or still 401 after a
    /// refresh.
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
    /// Temporary: rate limiting, a server error, the network (no answer
    /// within [`REDEEM_REQUEST_TIMEOUT`] included), or an answer that is not
    /// the agreed JSON.
    Unavailable,
    /// Temporary: rate limited (a 429 that is not `download_not_allowed`),
    /// with a `Retry-After` of 1 to 10 seconds to wait before asking again.
    Throttled { retry_after: Duration },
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
            Self::NotLinked => "account_not_linked",
            Self::ReauthRequired => "account_reauth_required",
            Self::AccountMismatch => "account_mismatch",
            Self::TicketExpired => "ticket_expired",
            Self::NoCommonFormat { .. } => "no_common_format",
            Self::DownloadNotAllowed { .. } => "download_not_allowed",
            Self::Unavailable | Self::Throttled { .. } => "download_failed",
            Self::Internal => "internal_error",
        }
    }

    /// Whether the website may retry with a new ticket.
    #[must_use]
    pub const fn retryable(&self) -> bool {
        matches!(
            self,
            Self::TicketExpired | Self::Unavailable | Self::Throttled { .. }
        )
    }

    /// Whether the local account cannot redeem the ticket: the job waits
    /// for a new sign-in, then asks again with the same ticket.
    #[must_use]
    pub const fn is_account_issue(&self) -> bool {
        matches!(
            self,
            Self::NotLinked | Self::ReauthRequired | Self::AccountMismatch
        )
    }

    /// Whether asking again, with the same ticket, may succeed.
    #[must_use]
    pub const fn is_temporary(&self) -> bool {
        matches!(self, Self::Unavailable | Self::Throttled { .. })
    }

    /// How long Meshy asked to wait before asking again, when it said.
    #[must_use]
    pub const fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Throttled { retry_after } => Some(*retry_after),
            _ => None,
        }
    }

    /// Fixed English wording for the job message.
    #[must_use]
    pub const fn message(&self) -> &'static str {
        match self {
            Self::NotLinked => "Meshy DCC is not connected to a Meshy account",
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
            Self::Unavailable | Self::Throttled { .. } => {
                "the Meshy service could not exchange the import ticket"
            }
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
    Pin<Box<dyn Future<Output = Result<RedeemAnswer, RedeemFailure>> + Send + 'a>>;

/// A future returned by [`TicketRedeemer::check_sign_in`].
pub type SignInCheck<'a> = Pin<Box<dyn Future<Output = Result<(), RedeemFailure>> + Send + 'a>>;

/// Exchanges import tickets for download URLs; a trait so the import service
/// can run against a test double.
pub trait TicketRedeemer: Send + Sync {
    /// The local sign-in, read from the credential file only: no network, no
    /// refresh, no lock. A job waiting for an account redeems again once it
    /// is replaced.
    fn sign_in(&self) -> SignIn;

    /// Whether the local sign-in can redeem a ticket, without asking Meshy
    /// about one: an account issue ([`RedeemFailure::is_account_issue`])
    /// says it cannot before the user signs in again, any other failure that
    /// it is not known. An access token that is due is renewed, as the redeem
    /// would; otherwise nothing leaves this computer. Whose ticket it is
    /// shows only when it is redeemed.
    fn check_sign_in(&self) -> SignInCheck<'_> {
        let answer = match self.sign_in() {
            SignIn::SignedOut => Err(RedeemFailure::NotLinked),
            SignIn::ReauthRequired => Err(RedeemFailure::ReauthRequired),
            SignIn::SignedIn { .. } | SignIn::Unreadable => Ok(()),
        };
        Box::pin(std::future::ready(answer))
    }

    /// Ask once to exchange `ticket` for its download URL, in one of
    /// `formats` (the target connector's, in its order of preference).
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
            Ok(Some(StoredAuth::ReauthRequired(_))) => return Err(RedeemFailure::ReauthRequired),
            Ok(None) => return Err(RedeemFailure::NotLinked),
            Err(_) => return Err(RedeemFailure::Internal),
        };
        let mut profile = CloudProfile::for_region(stored.region);
        profile.oauth_issuer = stored.issuer;
        profile.mcp_resource = stored.mcp_resource;
        AuthManager::new(self.store.clone(), profile)
            .map(AuthManager::without_env_api_key)
            .map_err(|_| RedeemFailure::Internal)
    }

    /// See [`TicketRedeemer::check_sign_in`].
    async fn usable_sign_in(&self) -> Result<(), RedeemFailure> {
        if let Ok(Some(StoredAuth::Credentials(creds))) = self.store.load()
            && !creds.is_expiring_within(REFRESH_WINDOW_SECS, now_unix_secs())
        {
            return Ok(());
        }
        self.auth()?
            .resolve_bearer_token()
            .await
            .map(drop)
            .map_err(refresh_failure)
    }

    async fn redeem_ticket(
        &self,
        ticket: &str,
        formats: &[String],
    ) -> Result<RedeemAnswer, RedeemFailure> {
        // Meshy refuses a malformed list as `invalid_formats`: never send one.
        if !are_redeem_formats(formats) {
            return Err(RedeemFailure::Internal);
        }
        let auth = self.auth()?;
        let mut credential = auth.resolve_bearer_token().await.map_err(refresh_failure)?;
        let mut refreshed_after_401 = false;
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
                .timeout(REDEEM_REQUEST_TIMEOUT)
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
                return match answer.get("status").and_then(Value::as_str) {
                    // Only a `ready` answer hands over the file.
                    Some("ready") => {
                        let asset = serde_json::from_value::<RedeemedAsset>(answer)
                            .map_err(|_| RedeemFailure::Unavailable)?;
                        // Meshy picks one of the formats asked for.
                        if !formats.contains(&asset.format) {
                            return Err(RedeemFailure::Internal);
                        }
                        Ok(RedeemAnswer::Ready(asset))
                    }
                    // Of a `preparing` answer only the wait is read.
                    Some("preparing") => Ok(RedeemAnswer::Preparing {
                        retry_after: preparing_wait(answer.get("retry_after_ms")),
                    }),
                    // Any other is not the agreed answer.
                    _ => Err(RedeemFailure::Unavailable),
                };
            }
            let challenge = resp
                .headers()
                .get(http::header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let rate_limit_wait = crate::short_retry_after(resp.headers());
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
                // Temporary: the job asks again, after the wait named here
                // when it is short.
                429 => {
                    return Err(rate_limit_wait
                        .map_or(RedeemFailure::Unavailable, |retry_after| {
                            RedeemFailure::Throttled { retry_after }
                        }));
                }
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
    fn sign_in(&self) -> SignIn {
        self.store.sign_in()
    }

    fn check_sign_in(&self) -> SignInCheck<'_> {
        Box::pin(self.usable_sign_in())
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

/// The wait of a `preparing` answer: its `retry_after_ms` when that is an
/// integer from 1000 to 10000, otherwise [`DEFAULT_PREPARING_WAIT`].
fn preparing_wait(retry_after_ms: Option<&Value>) -> Duration {
    retry_after_ms
        .and_then(Value::as_u64)
        .filter(|ms| PREPARING_WAIT_MS.contains(ms))
        .map_or(DEFAULT_PREPARING_WAIT, Duration::from_millis)
}

/// How a failed token refresh (or a missing sign-in) ends the redeem.
fn refresh_failure(err: CloudError) -> RedeemFailure {
    match err {
        // Signed out meanwhile.
        CloudError::NotSignedIn => RedeemFailure::NotLinked,
        CloudError::MissingRefreshToken | CloudError::ReauthRequired => {
            RedeemFailure::ReauthRequired
        }
        CloudError::OAuthProtocol { error, .. } => match error.as_str() {
            "invalid_grant" => RedeemFailure::ReauthRequired,
            "temporarily_unavailable" => RedeemFailure::Unavailable,
            _ => RedeemFailure::Internal,
        },
        // A rate-limited refresh names its wait like a rate-limited redeem.
        CloudError::HttpStatus {
            status: 429,
            retry_after: Some(retry_after),
            ..
        } => RedeemFailure::Throttled { retry_after },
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
