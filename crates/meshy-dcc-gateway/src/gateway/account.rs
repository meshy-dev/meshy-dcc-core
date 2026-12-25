//! The Meshy account a gateway imports with: where its credentials live,
//! what the management page and the website routes see of them, and the browser sign-ins
//! ("links") that connect it.
//!
//! One [`GatewayAccount`] serves a gateway (shared by registry directory,
//! like its host launches), so the management page, the website routes and
//! the import service read the same credential configuration and the same
//! table of sign-ins waiting for the browser. Only one sign-in waits at a
//! time: starting one for another region replaces it.
//!
//! The account view reads the sign-in table first and the credential file
//! second, and a sign-in writes the credentials before it leaves the table,
//! so a reader never sees a finished sign-in with the old credentials.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde::Serialize;

use meshy_dcc_cloud::link::{LINK_TTL, LinkOutcome, LinkParams, LinkSession};
use meshy_dcc_cloud::redeem::{MeshyTicketRedeemer, RedeemFuture, SignInCheck, TicketRedeemer};
use meshy_dcc_cloud::token_store::now_unix_secs;
use meshy_dcc_cloud::{
    AuthManager, CloudError, CloudProfile, RedeemUrl, SignIn, StoredAuth, TokenStore,
};

pub use meshy_dcc_cloud::Region;

use super::extension::ActivityProbe;
use super::state::GatewayState;

/// A waiting sign-in is handed out again while it has at least this long left.
const LINK_REUSE_MIN: Duration = Duration::from_secs(60);

/// Where a gateway keeps its Meshy credentials and which endpoints it signs in
/// at. Everything but the defaults is for hermetic tests.
#[derive(Debug, Clone, Default)]
pub struct AccountConfig {
    /// Credential directory; the default store when `None`.
    pub token_store_dir: Option<PathBuf>,
    pub mcp_url_override: Option<String>,
    pub oauth_issuer_override: Option<String>,
    /// Ignore `MESHY_API_KEY` for Hosted MCP calls.
    pub disable_env_api_key: bool,
    /// Where import tickets are redeemed, when not at the credentials'
    /// issuer (`MESHY_DCC_REDEEM_URL`).
    pub redeem_url: Option<RedeemUrl>,
}

impl AccountConfig {
    /// The configuration of a gateway's account: the defaults, and the
    /// redeem address `MESHY_DCC_REDEEM_URL` names, read now, once.
    #[must_use]
    pub fn for_gateway() -> Self {
        Self {
            redeem_url: RedeemUrl::from_env(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn token_store(&self) -> TokenStore {
        match &self.token_store_dir {
            Some(dir) => TokenStore::new(dir),
            None => TokenStore::default_store(),
        }
    }

    /// The endpoints of `region`, with this configuration's overrides.
    #[must_use]
    pub fn cloud_profile(&self, region: Region) -> CloudProfile {
        let mut profile = CloudProfile::from_env(region);
        if let Some(ref mcp) = self.mcp_url_override {
            profile.mcp_resource = mcp.clone();
        }
        if let Some(ref issuer) = self.oauth_issuer_override {
            profile.oauth_issuer = issuer.clone();
        }
        profile
    }

    /// An OAuth manager for `region`. Builds an HTTP client; no network.
    ///
    /// # Errors
    ///
    /// The HTTP client could not be built.
    pub fn auth_manager(&self, region: Region) -> Result<AuthManager, CloudError> {
        let auth = AuthManager::new(self.token_store(), self.cloud_profile(region))?;
        Ok(if self.disable_env_api_key {
            auth.without_env_api_key()
        } else {
            auth
        })
    }
}

/// Whether the credential file holds a sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    SignedIn,
    SignedOut,
    ReauthRequired,
}

/// The credential file's sign-in, read once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignInStates {
    /// Whether the file holds a sign-in: credentials (an expired access
    /// token counts) are [`AccountState::SignedIn`], the marker a refused
    /// refresh leaves [`AccountState::ReauthRequired`].
    pub stored: AccountState,
    /// Whether that sign-in can make calls now: also
    /// [`AccountState::ReauthRequired`] for credentials whose access token
    /// expires within the refresh window and cannot be renewed (the last
    /// refresh failed, or there is no refresh token).
    pub usable: AccountState,
}

/// The account as this computer sees it: from the credential file and this
/// gateway's sign-in table only. No network, no refresh, no lock, and never
/// `MESHY_API_KEY`. Never names the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountView {
    pub state: AccountState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<Region>,
    /// A sign-in is waiting for the browser.
    pub link_pending: bool,
    /// Why the last sign-in failed: `access_denied`, `exchange_failed` or
    /// `expired`. Cleared by a new sign-in or a successful one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_error: Option<&'static str>,
}

/// What a started (or reused) sign-in hands to the browser.
#[derive(Debug, Clone)]
pub struct LinkStart {
    pub params: LinkParams,
    /// Seconds the callback listener still waits.
    pub expires_in: u64,
    /// The sign-in was already waiting, started by an earlier call (another
    /// surface's, say), and stays that call's.
    pub reused: bool,
}

/// The Meshy account of one gateway. Clones share everything.
#[derive(Clone)]
pub struct GatewayAccount {
    inner: Arc<Inner>,
}

struct Inner {
    config: RwLock<AccountConfig>,
    links: Mutex<Links>,
    /// Serializes starting sign-ins, so two requests cannot both start one.
    starting: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Links {
    active: Option<ActiveLink>,
    error: Option<&'static str>,
    next_id: u64,
}

struct ActiveLink {
    id: u64,
    region: Region,
    session: LinkSession,
}

impl Inner {
    /// A sign-in ended: forget it and record why, unless it was replaced.
    fn finish(&self, id: u64, outcome: &LinkOutcome) {
        let ended = {
            let mut links = self.links.lock();
            if links.active.as_ref().is_none_or(|active| active.id != id) {
                return;
            }
            links.error = outcome.link_error();
            links.active.take()
        };
        // Dropped outside the lock; it only signals the listener to close.
        drop(ended);
    }
}

impl GatewayAccount {
    #[must_use]
    pub fn new(config: AccountConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config: RwLock::new(config),
                links: Mutex::default(),
                starting: tokio::sync::Mutex::new(()),
            }),
        }
    }

    /// The account of the gateway `state`, shared by every service of that
    /// gateway (the management page, the website routes, the import service).
    #[must_use]
    pub fn for_gateway(state: &GatewayState) -> Self {
        gateway_account(state.registry.registry_dir())
    }

    #[must_use]
    pub fn config(&self) -> AccountConfig {
        self.inner.config.read().clone()
    }

    /// Replace the configuration (hermetic tests).
    pub fn configure(&self, config: AccountConfig) {
        *self.inner.config.write() = config;
    }

    #[must_use]
    pub fn token_store(&self) -> TokenStore {
        self.inner.config.read().token_store()
    }

    /// The account view, the sign-in table read before the credential file.
    /// Credentials count as signed in also when they need a new sign-in; see
    /// [`Self::usable_view`].
    #[must_use]
    pub fn view(&self) -> AccountView {
        let (link_pending, link_error) = self.link_state();
        let (states, region) = self.sign_in_states_at(now_unix_secs());
        AccountView {
            state: states.stored,
            region,
            link_pending,
            link_error,
        }
    }

    /// [`Self::view`] with the state [`Self::usable_state`] reports: what a
    /// page that asks the user to sign in again shows.
    #[must_use]
    pub fn usable_view(&self) -> AccountView {
        let (link_pending, link_error) = self.link_state();
        let (states, region) = self.sign_in_states_at(now_unix_secs());
        AccountView {
            state: states.usable,
            region,
            link_pending,
            link_error,
        }
    }

    /// Whether this computer's Meshy sign-in can make calls now
    /// ([`SignInStates::usable`]).
    #[must_use]
    pub fn usable_state(&self) -> AccountState {
        self.sign_in_states().usable
    }

    /// The credential file read once: whether it holds a sign-in and whether
    /// that sign-in can make calls now.
    #[must_use]
    pub fn sign_in_states(&self) -> SignInStates {
        self.sign_in_states_at(now_unix_secs()).0
    }

    fn link_state(&self) -> (bool, Option<&'static str>) {
        let links = self.inner.links.lock();
        (links.active.is_some(), links.error)
    }

    /// The states at `now_secs` and the region of the stored sign-in. No
    /// network, no refresh, no lock, never `MESHY_API_KEY`; a file that
    /// cannot be read is signed out.
    fn sign_in_states_at(&self, now_secs: u64) -> (SignInStates, Option<Region>) {
        let both = |state| SignInStates {
            stored: state,
            usable: state,
        };
        match self.token_store().load() {
            Ok(Some(StoredAuth::Credentials(creds))) => (
                SignInStates {
                    stored: AccountState::SignedIn,
                    usable: if creds.needs_sign_in(now_secs) {
                        AccountState::ReauthRequired
                    } else {
                        AccountState::SignedIn
                    },
                },
                Some(creds.region),
            ),
            Ok(Some(StoredAuth::ReauthRequired(marker))) => {
                (both(AccountState::ReauthRequired), Some(marker.region))
            }
            Ok(None) | Err(_) => (both(AccountState::SignedOut), None),
        }
    }

    /// Start a sign-in for `region`, or hand out the one already waiting for
    /// it with at least a minute left. Another region's sign-in is closed.
    /// No network: the code is exchanged when the browser comes back.
    ///
    /// # Errors
    ///
    /// The loopback listener could not be opened.
    pub async fn start_link(&self, region: Region) -> Result<LinkStart, CloudError> {
        let _starting = self.inner.starting.lock().await;
        let (replaced, id) = {
            let mut links = self.inner.links.lock();
            if let Some(active) = links.active.as_ref()
                && active.region == region
                && active.session.remaining() >= LINK_REUSE_MIN
            {
                return Ok(LinkStart {
                    params: active.session.params().clone(),
                    expires_in: active.session.remaining().as_secs(),
                    reused: true,
                });
            }
            links.error = None;
            links.next_id += 1;
            (links.active.take(), links.next_id)
        };
        drop(replaced);

        let auth = self.config().auth_manager(region)?;
        let metadata = auth.metadata_without_discovery();
        let weak = Arc::downgrade(&self.inner);
        let session = auth
            .start_link(metadata, LINK_TTL, move |outcome| {
                if let Some(inner) = weak.upgrade() {
                    inner.finish(id, &outcome);
                }
            })
            .await?;
        let start = LinkStart {
            params: session.params().clone(),
            expires_in: LINK_TTL.as_secs(),
            reused: false,
        };
        self.inner.links.lock().active = Some(ActiveLink {
            id,
            region,
            session,
        });
        Ok(start)
    }

    /// The browser authorization URL of a sign-in for `region`: discovery's
    /// authorization endpoint when this process discovered one, else the
    /// region's website sign-in page.
    ///
    /// # Errors
    ///
    /// The authorization endpoint is not a URL.
    pub fn authorize_url(&self, region: Region, params: &LinkParams) -> Result<String, CloudError> {
        let auth = self.config().auth_manager(region)?;
        auth.build_authorize_url(&auth.metadata_without_discovery(), params)
    }

    /// Close the sign-in waiting for the browser, if any.
    pub fn cancel_link(&self) {
        let cancelled = self.inner.links.lock().active.take();
        drop(cancelled);
    }

    /// Close the sign-in `start` started, if it started one (it did not
    /// reuse another call's) and nothing has replaced it since.
    pub fn cancel_started_link(&self, start: &LinkStart) {
        if start.reused {
            return;
        }
        let cancelled = {
            let mut links = self.inner.links.lock();
            if links
                .active
                .as_ref()
                .is_some_and(|active| active.session.params().state == start.params.state)
            {
                links.active.take()
            } else {
                None
            }
        };
        drop(cancelled);
    }

    /// Whether a sign-in is waiting for the browser.
    #[must_use]
    pub fn link_pending(&self) -> bool {
        self.inner.links.lock().active.is_some()
    }

    /// Reports a waiting sign-in as activity, so a gateway that would stop
    /// when idle keeps its callback listener up.
    #[must_use]
    pub fn activity_probe(&self) -> ActivityProbe {
        let account = self.clone();
        Arc::new(move || account.link_pending())
    }
}

impl TicketRedeemer for GatewayAccount {
    fn sign_in(&self) -> SignIn {
        self.token_store().sign_in()
    }

    fn check_sign_in(&self) -> SignInCheck<'_> {
        let store = self.token_store();
        Box::pin(async move { MeshyTicketRedeemer::new(store).check_sign_in().await })
    }

    fn redeem<'a>(&'a self, ticket: &'a str, formats: &'a [String]) -> RedeemFuture<'a> {
        let config = self.config();
        Box::pin(async move {
            MeshyTicketRedeemer::new(config.token_store())
                .with_redeem_url(config.redeem_url)
                .redeem(ticket, formats)
                .await
        })
    }
}

/// The account shared by the services of the gateway whose registry is
/// `registry_dir`.
fn gateway_account(registry_dir: &Path) -> GatewayAccount {
    static ACCOUNTS: OnceLock<Mutex<HashMap<PathBuf, GatewayAccount>>> = OnceLock::new();
    ACCOUNTS
        .get_or_init(Mutex::default)
        .lock()
        .entry(registry_dir.to_path_buf())
        .or_insert_with(|| GatewayAccount::new(AccountConfig::for_gateway()))
        .clone()
}

#[cfg(test)]
#[path = "account_tests.rs"]
mod tests;
