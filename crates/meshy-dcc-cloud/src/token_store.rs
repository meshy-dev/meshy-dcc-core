//! Secure credential persistence (`auth.json` with `0600` permissions on Unix)
//! and dual-layer single-flight refresh lock (in-process `tokio::sync::Mutex` +
//! cross-process `fs4` OS file lock + monotonic `generation` counter).
//!
//! `auth.json` holds either the signed-in credentials or, after Meshy refused
//! the refresh token, a marker saying the user has to sign in again
//! ([`StoredAuth`]). The marker keeps the region and account but no token.

use std::collections::HashMap;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use fs4::FileExt;
use parking_lot::Mutex as SyncMutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::profile::Region;
use crate::{CloudError, ENV_MESHY_API_KEY};

/// Environment variable overriding the `meshy-dcc` state root (matches `meshy-dcc-paths`).
const ENV_DATA_DIR: &str = "MESHY_DCC_DATA_DIR";
const AUTH_FILE_NAME: &str = "auth.json";
const AUTH_LOCK_FILE_NAME: &str = "auth.lock";

/// Default proactive refresh window before access-token expiry (seconds).
pub const REFRESH_WINDOW_SECS: u64 = 60;

/// Process-wide map of async mutexes keyed by lock file path so concurrent
/// callers in the same process serialize before touching the OS file lock.
static IN_PROCESS_REFRESH_LOCKS: OnceLock<SyncMutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>> =
    OnceLock::new();

fn process_mutex_for(lock_path: &Path) -> Arc<AsyncMutex<()>> {
    let map = IN_PROCESS_REFRESH_LOCKS.get_or_init(|| SyncMutex::new(HashMap::new()));
    let mut guard = map.lock();
    guard
        .entry(lock_path.to_path_buf())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

/// Current Unix timestamp in whole seconds.
#[must_use]
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Source of the active bearer credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    OAuthStore,
    EnvApiKey,
}

/// Persisted OAuth 2.1 credentials stored in `<dir>/auth.json`.
///
/// The custom [`fmt::Debug`] implementation redacts all token values.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCredentials {
    pub region: Region,
    pub issuer: String,
    pub mcp_resource: String,
    pub client_id: String,
    pub access_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Access token expiry timestamp (Unix epoch seconds).
    pub expires_at: u64,
    /// Monotonic counter incremented on every write/refresh to prevent replay.
    #[serde(default = "default_generation")]
    pub generation: u64,
    /// Last update timestamp (Unix epoch seconds).
    #[serde(default)]
    pub updated_at: u64,
    /// The Meshy user the tokens belong to, as the token endpoint named it.
    /// Credentials stored before it was recorded get it on their next refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// Where the tokens are refreshed: the token endpoint of the sign-in
    /// that stored them. Credentials stored without it refresh at the
    /// issuer's known endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    /// Names the sign-in that stored these credentials: each sign-in gets a
    /// new one and a token refresh keeps it, so it tells a new sign-in from
    /// a refresh. Credentials stored before it was recorded have none until
    /// their next refresh or sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in_id: Option<String>,
    /// When (Unix epoch seconds) the last attempt to refresh these tokens
    /// failed for a reason other than Meshy refusing the refresh token (that
    /// stores a [`ReauthMarker`] instead): no answer, an error status, an
    /// answer that cannot be read. Only a refresh writes it; a successful
    /// refresh or a new sign-in stores credentials without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_failed_at: Option<u64>,
}

/// What `auth.json` holds once Meshy refused the refresh token: the user has
/// to sign in again. No token is kept. Signing in again replaces it.
///
/// The custom [`fmt::Debug`] implementation redacts `user_id`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReauthMarker {
    /// Always `true`; tells the marker from credentials.
    pub reauth_required: bool,
    pub region: Region,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// One more than the generation of the credentials it replaced.
    pub generation: u64,
}

impl fmt::Debug for ReauthMarker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReauthMarker")
            .field("region", &self.region)
            .field("user_id", &self.user_id.as_ref().map(|_| "[REDACTED]"))
            .field("generation", &self.generation)
            .finish()
    }
}

/// The two things `auth.json` can hold.
// Read once per request and dropped: boxing the credentials buys nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredAuth {
    /// Signed in.
    Credentials(StoredCredentials),
    /// Meshy refused the refresh token; sign in again.
    ReauthRequired(ReauthMarker),
}

impl StoredAuth {
    #[must_use]
    pub fn region(&self) -> Region {
        match self {
            Self::Credentials(creds) => creds.region,
            Self::ReauthRequired(marker) => marker.region,
        }
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        match self {
            Self::Credentials(creds) => creds.generation,
            Self::ReauthRequired(marker) => marker.generation,
        }
    }

    /// The credentials, when signed in.
    #[must_use]
    pub fn into_credentials(self) -> Option<StoredCredentials> {
        match self {
            Self::Credentials(creds) => Some(creds),
            Self::ReauthRequired(_) => None,
        }
    }
}

/// The Meshy account this computer is connected to, from `auth.json` only
/// (never `MESHY_API_KEY`, never the network).
#[derive(Clone, PartialEq, Eq)]
pub enum LocalAccount {
    /// Credentials are stored (an expired access token still counts).
    SignedIn {
        region: Region,
        user_id: Option<String>,
    },
    /// No credentials, or they cannot be read.
    SignedOut,
    /// Meshy refused the refresh token; the user has to connect again.
    ReauthRequired { region: Region },
}

impl fmt::Debug for LocalAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SignedIn { region, user_id } => f
                .debug_struct("SignedIn")
                .field("region", region)
                .field("user_id", &user_id.as_ref().map(|_| "[REDACTED]"))
                .finish(),
            Self::SignedOut => f.write_str("SignedOut"),
            Self::ReauthRequired { region } => f
                .debug_struct("ReauthRequired")
                .field("region", region)
                .finish(),
        }
    }
}

/// Which sign-in `auth.json` holds, from the file only: no network, no
/// lock, never `MESHY_API_KEY`. A token refresh keeps the sign-in; a new
/// sign-in (in the browser, the management page or the terminal) replaces
/// it.
#[derive(Clone, PartialEq, Eq)]
pub enum SignIn {
    /// No credentials.
    SignedOut,
    /// Meshy refused the refresh token: the user has to sign in again.
    ReauthRequired,
    /// Signed in. `id` names the sign-in. Credentials stored without a
    /// name (before sign-ins were named, or by an older writer) are named
    /// by their generation and when they were stored: any new credentials
    /// there may be a sign-in, so none is missed (also when signing out and
    /// in again starts the generations over), and a refresh may pass for
    /// one.
    SignedIn { id: String },
    /// `auth.json` cannot be read.
    Unreadable,
}

impl SignIn {
    /// Whether this is a sign-in that replaced `before`: signed in, and not
    /// the sign-in `before` was.
    #[must_use]
    pub fn replaced(&self, before: &Self) -> bool {
        matches!(self, Self::SignedIn { .. }) && self != before
    }
}

impl fmt::Debug for SignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SignedOut => "SignedOut",
            Self::ReauthRequired => "ReauthRequired",
            Self::SignedIn { .. } => "SignedIn",
            Self::Unreadable => "Unreadable",
        })
    }
}

fn default_token_type() -> String {
    "Bearer".to_string()
}

fn default_generation() -> u64 {
    1
}

impl StoredCredentials {
    /// Returns `true` if the access token has expired or expires within `window_secs`.
    #[must_use]
    pub fn is_expiring_within(&self, window_secs: u64, now_secs: u64) -> bool {
        now_secs.saturating_add(window_secs) >= self.expires_at
    }

    /// Whether a refresh token is stored (a blank one does not count).
    #[must_use]
    pub fn has_refresh_token(&self) -> bool {
        self.refresh_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty())
    }

    /// Whether the user has to sign in again before these credentials can
    /// make a call, as far as the file tells at `now_secs`: the access token
    /// expires within the refresh window (when a call would renew it first)
    /// and cannot be renewed, because the last refresh failed or there is
    /// no refresh token. No network: a refresh that would fail now but was
    /// never tried does not count, and a refresh that failed while the
    /// access token still has time left (after a refused call) counts only
    /// once the token is due.
    #[must_use]
    pub fn needs_sign_in(&self, now_secs: u64) -> bool {
        self.is_expiring_within(REFRESH_WINDOW_SECS, now_secs)
            && (self.refresh_failed_at.is_some() || !self.has_refresh_token())
    }
}

impl fmt::Debug for StoredCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredCredentials")
            .field("region", &self.region)
            .field("issuer", &self.issuer)
            .field("mcp_resource", &self.mcp_resource)
            .field("client_id", &self.client_id)
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .field("expires_at", &self.expires_at)
            .field("generation", &self.generation)
            .field("updated_at", &self.updated_at)
            .field("user_id", &self.user_id.as_ref().map(|_| "[REDACTED]"))
            .field("token_endpoint", &self.token_endpoint)
            .field(
                "sign_in_id",
                &self.sign_in_id.as_ref().map(|_| "[REDACTED]"),
            )
            .field("refresh_failed_at", &self.refresh_failed_at)
            .finish()
    }
}

/// Names a sign-in or API key without telling anything about it: a hash with
/// a salt only this process has. The same credential keeps its name while the
/// process runs, and no two share one.
fn session_of(kind: &str, secret: &str) -> String {
    static SALT: OnceLock<[u8; 16]> = OnceLock::new();
    let salt = SALT.get_or_init(|| uuid::Uuid::new_v4().into_bytes());
    let digest = Sha256::new()
        .chain_update(salt)
        .chain_update(kind)
        .chain_update([0])
        .chain_update(secret)
        .finalize();
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn session_of_api_key(key: &str) -> String {
    session_of("api-key", key.trim())
}

impl StoredCredentials {
    /// The name of this sign-in: `sign_in_id`, or for credentials stored
    /// without one a hash of their token, which the refresh that replaces the
    /// token stores as their `sign_in_id`.
    pub(crate) fn sign_in_name(&self) -> String {
        self.sign_in_id.clone().unwrap_or_else(|| {
            let digest = Sha256::digest(&self.access_token);
            digest[..16].iter().map(|b| format!("{b:02x}")).collect()
        })
    }

    /// Which sign-in this is, for [`AuthStatus::session`]. A token refresh
    /// keeps it.
    fn session(&self) -> String {
        session_of("sign-in", &self.sign_in_name())
    }
}

/// Active bearer credential ready for an outbound request.
///
/// The custom [`fmt::Debug`] implementation redacts the bearer token.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedCredential {
    pub bearer_token: String,
    pub source: CredentialSource,
    pub generation: u64,
    pub expires_at: Option<u64>,
    pub region: Region,
    /// The issuer the stored credentials came from (`None` for an API key).
    pub issuer: Option<String>,
    /// The sign-in or key this is, as [`AuthStatus::session`] names it.
    pub session: String,
}

impl ResolvedCredential {
    /// The bearer credential of stored OAuth credentials.
    #[must_use]
    pub fn from_stored(creds: StoredCredentials) -> Self {
        Self {
            session: creds.session(),
            bearer_token: creds.access_token,
            source: CredentialSource::OAuthStore,
            generation: creds.generation,
            expires_at: Some(creds.expires_at),
            region: creds.region,
            issuer: Some(creds.issuer),
        }
    }
}

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedCredential")
            .field("bearer_token", &"[REDACTED]")
            .field("source", &self.source)
            .field("generation", &self.generation)
            .field("expires_at", &self.expires_at)
            .field("region", &self.region)
            .field("issuer", &self.issuer)
            .finish()
    }
}

/// Public-safe authentication status summary (contains no secret material).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthStatus {
    pub signed_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<CredentialSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<Region>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_resource: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in_secs: Option<i64>,
    pub expired: bool,
    pub has_refresh_token: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    pub store_path: PathBuf,
    /// Meshy refused the stored refresh token: not signed in, and the user
    /// has to sign in again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reauth_required: bool,
    /// Signed in, but the last attempt to refresh the tokens failed. Once
    /// the access token is due, calls fail until a refresh succeeds or the
    /// user signs in again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refresh_failed: bool,
    /// Names the sign-in or API key calls are made with, and changes with it,
    /// also when signing out and in again starts the generations over. Says
    /// nothing about the account or its tokens, and means nothing outside
    /// this process, so it is not serialized.
    #[serde(skip)]
    pub session: Option<String>,
}

/// Guard holding both the in-process async mutex and the cross-process `fs4` file lock.
pub struct RefreshLockGuard {
    file: File,
    _process_guard: OwnedMutexGuard<()>,
}

impl Drop for RefreshLockGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

/// Filesystem-backed OAuth credential store with `0600` Unix permissions and
/// single-flight cross-process locking.
#[derive(Debug, Clone)]
pub struct TokenStore {
    root_dir: PathBuf,
}

impl TokenStore {
    /// Create a token store rooted at the default Meshy DCC directory:
    /// `MESHY_DCC_DATA_DIR` when set, otherwise `~/.meshy-dcc`.
    #[must_use]
    pub fn default_store() -> Self {
        Self::new(default_store_dir())
    }

    /// Create a token store rooted at an explicit directory.
    #[must_use]
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
        }
    }

    #[must_use]
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    #[must_use]
    pub fn auth_path(&self) -> PathBuf {
        self.root_dir.join(AUTH_FILE_NAME)
    }

    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.root_dir.join(AUTH_LOCK_FILE_NAME)
    }

    /// Read `auth.json`: the credentials, the marker saying the user has to
    /// sign in again, or `Ok(None)` if there is no file. Reading takes no
    /// lock: the file is only ever replaced whole.
    pub fn load(&self) -> Result<Option<StoredAuth>, CloudError> {
        let path = self.auth_path();
        match std::fs::read_to_string(&path) {
            Ok(raw) => {
                let value: serde_json::Value = serde_json::from_str(&raw)?;
                if value.get("reauth_required") == Some(&serde_json::Value::Bool(true)) {
                    return Ok(Some(StoredAuth::ReauthRequired(serde_json::from_value(
                        value,
                    )?)));
                }
                Ok(Some(StoredAuth::Credentials(serde_json::from_value(
                    value,
                )?)))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(CloudError::Io(err)),
        }
    }

    /// The stored credentials, if signed in ([`Self::load`] without the marker).
    pub fn load_credentials(&self) -> Result<Option<StoredCredentials>, CloudError> {
        Ok(self.load()?.and_then(StoredAuth::into_credentials))
    }

    /// The account `auth.json` names. A file that cannot be read counts as
    /// signed out. Reads only this file.
    #[must_use]
    pub fn local_account(&self) -> LocalAccount {
        match self.load() {
            Ok(Some(StoredAuth::Credentials(creds))) => LocalAccount::SignedIn {
                region: creds.region,
                user_id: creds.user_id.filter(|id| !id.is_empty()),
            },
            Ok(Some(StoredAuth::ReauthRequired(marker))) => LocalAccount::ReauthRequired {
                region: marker.region,
            },
            Ok(None) | Err(_) => LocalAccount::SignedOut,
        }
    }

    /// Which sign-in `auth.json` holds. Reads only this file, without the
    /// lock.
    #[must_use]
    pub fn sign_in(&self) -> SignIn {
        match self.load() {
            Ok(None) => SignIn::SignedOut,
            Ok(Some(StoredAuth::ReauthRequired(_))) => SignIn::ReauthRequired,
            Ok(Some(StoredAuth::Credentials(creds))) => SignIn::SignedIn {
                id: creds.sign_in_id.unwrap_or_else(|| {
                    format!("unnamed-{}-{}", creds.generation, creds.updated_at)
                }),
            },
            Err(_) => SignIn::Unreadable,
        }
    }

    /// Atomically persist `creds` to `auth.json` with `0600` permissions on Unix.
    pub fn save(&self, creds: &StoredCredentials) -> Result<(), CloudError> {
        self.write_file(&serde_json::to_vec_pretty(creds)?)
    }

    /// Replace the credentials with `marker`, while holding the refresh lock.
    pub(crate) fn save_marker_locked(
        &self,
        marker: &ReauthMarker,
        _lock: &RefreshLockGuard,
    ) -> Result<(), CloudError> {
        self.write_file(&serde_json::to_vec_pretty(marker)?)
    }

    /// Replace the credentials with `creds`, while holding the refresh lock.
    pub(crate) fn save_locked(
        &self,
        creds: &StoredCredentials,
        _lock: &RefreshLockGuard,
    ) -> Result<(), CloudError> {
        self.save(creds)
    }

    fn write_file(&self, payload: &[u8]) -> Result<(), CloudError> {
        std::fs::create_dir_all(&self.root_dir)?;
        restrict_dir_permissions(&self.root_dir);

        let tmp_name = format!(".auth.{}.tmp", uuid::Uuid::new_v4());
        let tmp_path = self.root_dir.join(tmp_name);

        let write_result = (|| -> std::io::Result<()> {
            let mut file = create_restricted_file(&tmp_path)?;
            file.write_all(payload)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp_path, self.auth_path())?;
            restrict_file_permissions(&self.auth_path())?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_result?;
        Ok(())
    }

    /// Remove stored credentials cleanly. Returns `true` if a credential file existed.
    ///
    /// Takes the refresh lock first, so sign-out waits for a refresh already
    /// in flight (in this process or another) and that refresh cannot write
    /// the credentials back afterwards.
    pub async fn clear(&self) -> Result<bool, CloudError> {
        let lock = self.acquire_refresh_lock().await?;
        self.clear_locked(&lock)
    }

    /// Remove stored credentials while the caller already holds the refresh
    /// lock (for example, when the server refused the refresh token).
    pub(crate) fn clear_locked(&self, _lock: &RefreshLockGuard) -> Result<bool, CloudError> {
        let path = self.auth_path();
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(CloudError::Io(err)),
        }
    }

    /// Acquire both the in-process async mutex and the cross-process `fs4`
    /// exclusive file lock on `auth.lock`.
    pub async fn acquire_refresh_lock(&self) -> Result<RefreshLockGuard, CloudError> {
        std::fs::create_dir_all(&self.root_dir)?;
        let lock_path = self.lock_path();
        let mutex = process_mutex_for(&lock_path);
        let process_guard = mutex.lock_owned().await;

        let lock_path_for_blocking = lock_path.clone();
        let file = tokio::task::spawn_blocking(move || -> Result<File, std::io::Error> {
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path_for_blocking)?;
            let _ = restrict_file_permissions(&lock_path_for_blocking);
            FileExt::lock(&file)?;
            Ok(file)
        })
        .await
        .map_err(|err| CloudError::Io(std::io::Error::other(err.to_string())))??;

        Ok(RefreshLockGuard {
            file,
            _process_guard: process_guard,
        })
    }

    /// Return a public-safe status view of stored credentials and optional `MESHY_API_KEY`.
    pub fn status(&self, include_env_api_key: bool) -> Result<AuthStatus, CloudError> {
        let store_path = self.auth_path();
        if include_env_api_key
            && let Ok(key) = std::env::var(ENV_MESHY_API_KEY)
            && !key.trim().is_empty()
        {
            return Ok(AuthStatus {
                signed_in: true,
                source: Some(CredentialSource::EnvApiKey),
                region: None,
                issuer: None,
                mcp_resource: None,
                expires_at: None,
                expires_in_secs: None,
                expired: false,
                has_refresh_token: false,
                generation: None,
                store_path,
                reauth_required: false,
                refresh_failed: false,
                session: Some(session_of_api_key(&key)),
            });
        }

        match self.load()? {
            Some(StoredAuth::Credentials(creds)) => {
                let now = now_unix_secs();
                let expires_in_secs = (creds.expires_at as i64) - (now as i64);
                let has_refresh_token = creds.has_refresh_token();
                let session = Some(creds.session());
                Ok(AuthStatus {
                    signed_in: true,
                    source: Some(CredentialSource::OAuthStore),
                    region: Some(creds.region),
                    issuer: Some(creds.issuer),
                    mcp_resource: Some(creds.mcp_resource),
                    expires_at: Some(creds.expires_at),
                    expires_in_secs: Some(expires_in_secs),
                    expired: expires_in_secs <= 0,
                    has_refresh_token,
                    generation: Some(creds.generation),
                    store_path,
                    reauth_required: false,
                    refresh_failed: creds.refresh_failed_at.is_some(),
                    session,
                })
            }
            Some(StoredAuth::ReauthRequired(marker)) => Ok(AuthStatus {
                signed_in: false,
                source: None,
                region: Some(marker.region),
                issuer: None,
                mcp_resource: None,
                expires_at: None,
                expires_in_secs: None,
                expired: false,
                has_refresh_token: false,
                generation: Some(marker.generation),
                store_path,
                reauth_required: true,
                refresh_failed: false,
                session: None,
            }),
            None => Ok(AuthStatus {
                signed_in: false,
                source: None,
                region: None,
                issuer: None,
                mcp_resource: None,
                expires_at: None,
                expires_in_secs: None,
                expired: false,
                has_refresh_token: false,
                generation: None,
                store_path,
                reauth_required: false,
                refresh_failed: false,
                session: None,
            }),
        }
    }
}

/// Default credential directory: `MESHY_DCC_DATA_DIR` if set, else `~/.meshy-dcc`.
#[must_use]
pub fn default_store_dir() -> PathBuf {
    if let Some(override_dir) = std::env::var_os(ENV_DATA_DIR).filter(|v| !v.is_empty()) {
        return PathBuf::from(override_dir);
    }
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".meshy-dcc")
}

fn create_restricted_file(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn restrict_file_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn restrict_dir_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_credentials() -> StoredCredentials {
        StoredCredentials {
            region: Region::Global,
            issuer: "https://api.meshy.ai".to_string(),
            mcp_resource: "https://mcp.meshy.ai/mcp".to_string(),
            client_id: "meshy-dcc".to_string(),
            access_token: "msy_secret_access_token_value_12345".to_string(),
            refresh_token: Some("msy_secret_refresh_token_value_67890".to_string()),
            token_type: "Bearer".to_string(),
            scope: Some("mcp".to_string()),
            expires_at: now_unix_secs() + 3600,
            generation: 1,
            updated_at: now_unix_secs(),
            user_id: Some("user-secret-id-4242".to_string()),
            token_endpoint: None,
            sign_in_id: Some("sign-in-1".to_string()),
            refresh_failed_at: None,
        }
    }

    #[test]
    fn debug_output_redacts_all_tokens() {
        let creds = sample_credentials();
        let debug_creds = format!("{creds:?}");
        assert!(!debug_creds.contains("msy_secret_access_token_value_12345"));
        assert!(!debug_creds.contains("msy_secret_refresh_token_value_67890"));
        assert!(!debug_creds.contains("user-secret-id-4242"));
        assert!(debug_creds.contains("[REDACTED]"));

        let marker = ReauthMarker {
            reauth_required: true,
            region: Region::Cn,
            user_id: Some("user-secret-id-4242".to_string()),
            generation: 3,
        };
        assert!(!format!("{marker:?}").contains("user-secret-id-4242"));
        assert!(
            !format!("{:?}", StoredAuth::ReauthRequired(marker)).contains("user-secret-id-4242")
        );
        let account = LocalAccount::SignedIn {
            region: Region::Global,
            user_id: Some("user-secret-id-4242".to_string()),
        };
        assert!(!format!("{account:?}").contains("user-secret-id-4242"));

        let resolved = ResolvedCredential {
            bearer_token: "msy_live_bearer_secret_xyz".to_string(),
            source: CredentialSource::OAuthStore,
            generation: 2,
            expires_at: Some(creds.expires_at),
            region: Region::Global,
            issuer: Some("https://api.meshy.ai".to_string()),
            session: String::new(),
        };
        let debug_resolved = format!("{resolved:?}");
        assert!(!debug_resolved.contains("msy_live_bearer_secret_xyz"));
        assert!(debug_resolved.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn save_sets_unix_0600_permissions_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        let creds = sample_credentials();

        store.save(&creds).unwrap();
        let loaded = store.load().unwrap().expect("credentials should exist");
        assert_eq!(loaded, StoredAuth::Credentials(creds));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.auth_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "auth.json must have 0600 permissions on Unix");
        }

        let status = store.status(false).unwrap();
        assert!(status.signed_in);
        assert_eq!(status.source, Some(CredentialSource::OAuthStore));
        assert_eq!(status.generation, Some(1));
        assert!(status.has_refresh_token);
        let status_json = serde_json::to_string(&status).unwrap();
        assert!(!status_json.contains("msy_secret_access_token_value_12345"));
        assert!(!status_json.contains("msy_secret_refresh_token_value_67890"));

        assert!(store.clear().await.unwrap());
        assert!(!store.clear().await.unwrap());
        assert!(store.load().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_reauth_marker_is_its_own_state_not_a_broken_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        assert_eq!(store.local_account(), LocalAccount::SignedOut);

        std::fs::write(
            store.auth_path(),
            r#"{"reauth_required": true, "region": "cn", "user_id": "u-1", "generation": 7}"#,
        )
        .unwrap();
        let loaded = store.load().unwrap().expect("a marker");
        assert!(matches!(&loaded, StoredAuth::ReauthRequired(m) if m.region == Region::Cn));
        assert_eq!(loaded.generation(), 7);
        assert!(store.load_credentials().unwrap().is_none());
        assert_eq!(
            store.local_account(),
            LocalAccount::ReauthRequired { region: Region::Cn }
        );
        let status = store.status(false).unwrap();
        assert!(!status.signed_in);
        assert!(status.reauth_required);
        assert_eq!(status.region, Some(Region::Cn));

        // Credentials written over the marker count again.
        store.save(&sample_credentials()).unwrap();
        assert_eq!(
            store.local_account(),
            LocalAccount::SignedIn {
                region: Region::Global,
                user_id: Some("user-secret-id-4242".to_string()),
            }
        );
        let status = store.status(false).unwrap();
        assert!(status.signed_in);
        assert!(!status.reauth_required);
        let status_json = serde_json::to_value(&status).unwrap();
        assert!(
            status_json.get("reauth_required").is_none(),
            "{status_json}"
        );

        // A file that is not either counts as signed out.
        std::fs::write(store.auth_path(), "{ not json").unwrap();
        assert_eq!(store.local_account(), LocalAccount::SignedOut);
        std::fs::write(store.auth_path(), r#"{"reauth_required": false}"#).unwrap();
        assert_eq!(store.local_account(), LocalAccount::SignedOut);
    }

    /// The sign-in is read from the file alone. Only another sign-in
    /// replaces it: signing out or the reauth marker do not.
    #[test]
    fn the_sign_in_names_who_stored_the_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        assert_eq!(store.sign_in(), SignIn::SignedOut);

        let first = sample_credentials();
        store.save(&first).unwrap();
        let signed_in = store.sign_in();
        assert_eq!(
            signed_in,
            SignIn::SignedIn {
                id: "sign-in-1".to_string()
            }
        );
        assert!(!format!("{signed_in:?}").contains("sign-in-1"));
        assert!(!format!("{first:?}").contains("sign-in-1"));
        assert!(!signed_in.replaced(&signed_in));
        assert!(signed_in.replaced(&SignIn::SignedOut));
        assert!(signed_in.replaced(&SignIn::ReauthRequired));
        assert!(!SignIn::SignedOut.replaced(&signed_in));
        assert!(!SignIn::ReauthRequired.replaced(&signed_in));

        // A refresh keeps the sign-in.
        let mut refreshed = first.clone();
        refreshed.access_token = "msy_refreshed".to_string();
        refreshed.generation = 2;
        store.save(&refreshed).unwrap();
        assert!(!store.sign_in().replaced(&signed_in));

        // Credentials stored without a name: each generation may be a new
        // sign-in, whoever wrote it.
        let mut legacy = first.clone();
        legacy.sign_in_id = None;
        legacy.generation = 3;
        store.save(&legacy).unwrap();
        let raw = std::fs::read_to_string(store.auth_path()).unwrap();
        assert!(!raw.contains("sign_in_id"), "{raw}");
        let unnamed = store.sign_in();
        assert!(unnamed.replaced(&signed_in));
        assert!(!store.sign_in().replaced(&unnamed));
        legacy.generation = 4;
        store.save(&legacy).unwrap();
        assert!(store.sign_in().replaced(&unnamed));
        // An older writer signing out and in again starts the generations
        // over: the new credentials are still a new sign-in.
        legacy.generation = 1;
        legacy.updated_at = 1_700_000_000;
        store.save(&legacy).unwrap();
        let first_unnamed = store.sign_in();
        legacy.updated_at = 1_700_000_100;
        store.save(&legacy).unwrap();
        assert!(store.sign_in().replaced(&first_unnamed));
        // A named sign-in after them replaces them too.
        store.save(&first).unwrap();
        assert!(store.sign_in().replaced(&unnamed));

        std::fs::write(
            store.auth_path(),
            r#"{"reauth_required": true, "region": "global", "generation": 3}"#,
        )
        .unwrap();
        assert_eq!(store.sign_in(), SignIn::ReauthRequired);
        std::fs::write(store.auth_path(), "{ not json").unwrap();
        assert_eq!(store.sign_in(), SignIn::Unreadable);
    }

    #[test]
    fn credentials_without_a_user_id_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        let mut creds = sample_credentials();
        creds.user_id = None;
        store.save(&creds).unwrap();
        let raw = std::fs::read_to_string(store.auth_path()).unwrap();
        assert!(!raw.contains("user_id"), "{raw}");
        let account = store.local_account();
        assert_eq!(
            account,
            LocalAccount::SignedIn {
                region: Region::Global,
                user_id: None
            }
        );
    }

    /// When stored credentials need a new sign-in before they can make a
    /// call: the access token is due (expired, or within the refresh window
    /// a call renews it in) and cannot be renewed, because the last refresh
    /// failed or there is no refresh token. A due token that can still be
    /// refreshed does not, nor does a token with time left.
    #[test]
    fn credentials_need_a_sign_in_once_they_cannot_be_renewed() {
        let now = 1_000_000;
        let due_at = [now - 3600, now, now + REFRESH_WINDOW_SECS];
        let live_at = [now + REFRESH_WINDOW_SECS + 1, now + 3600];
        let with = |expires_at: u64, refresh_token: Option<&str>, failed: bool| StoredCredentials {
            expires_at,
            refresh_token: refresh_token.map(str::to_string),
            refresh_failed_at: failed.then_some(now - 5),
            ..sample_credentials()
        };

        for expires_at in due_at {
            assert!(!with(expires_at, Some("refresh"), false).needs_sign_in(now));
            assert!(with(expires_at, Some("refresh"), true).needs_sign_in(now));
            for refresh_token in [None, Some(""), Some("  ")] {
                let unrenewable = with(expires_at, refresh_token, false);
                assert!(!unrenewable.has_refresh_token());
                assert!(unrenewable.needs_sign_in(now), "{refresh_token:?}");
            }
        }
        for expires_at in live_at {
            for (refresh_token, failed) in [
                (Some("refresh"), false),
                (Some("refresh"), true),
                (None, false),
                (None, true),
            ] {
                assert!(
                    !with(expires_at, refresh_token, failed).needs_sign_in(now),
                    "{expires_at} {refresh_token:?} {failed}"
                );
            }
        }
    }

    /// The refresh failure is an optional field: files without it load as
    /// before, and it round-trips without touching the tokens' redaction.
    #[test]
    fn a_recorded_refresh_failure_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        let creds = sample_credentials();
        store.save(&creds).unwrap();
        let raw = std::fs::read_to_string(store.auth_path()).unwrap();
        assert!(!raw.contains("refresh_failed_at"), "{raw}");
        let status = store.status(false).unwrap();
        assert!(status.signed_in && !status.refresh_failed);
        let status_json = serde_json::to_string(&status).unwrap();
        assert!(!status_json.contains("refresh_failed"), "{status_json}");

        let failed = StoredCredentials {
            refresh_failed_at: Some(1_700_000_000),
            ..creds
        };
        store.save(&failed).unwrap();
        assert_eq!(store.load_credentials().unwrap(), Some(failed.clone()));
        let status = store.status(false).unwrap();
        assert!(status.signed_in && status.refresh_failed && !status.reauth_required);
        let status_json = serde_json::to_string(&status).unwrap();
        assert!(
            status_json.contains("\"refresh_failed\":true"),
            "{status_json}"
        );
        assert!(!status_json.contains("msy_secret"), "{status_json}");
        let debug = format!("{failed:?}");
        assert!(debug.contains("refresh_failed_at"));
        assert!(!debug.contains("msy_secret"), "{debug}");
        // Still the same sign-in, as far as the file tells.
        assert_eq!(
            store.local_account(),
            LocalAccount::SignedIn {
                region: Region::Global,
                user_id: Some("user-secret-id-4242".to_string()),
            }
        );
    }
}
