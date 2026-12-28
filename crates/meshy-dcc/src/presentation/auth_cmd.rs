//! CLI subcommands for `meshy-dcc auth` and `meshy-dcc assets`.

#[cfg(feature = "meshy-cloud")]
use std::str::FromStr;
#[cfg(feature = "meshy-cloud")]
use std::sync::Arc;

use clap::Subcommand;
#[cfg(feature = "meshy-cloud")]
use meshy_dcc_cloud::{AuthManager, CloudProfile, HostedMcpClient, Region, TokenStore};
use serde_json::Value;
#[cfg(feature = "meshy-cloud")]
use serde_json::json;

#[cfg(feature = "meshy-cloud")]
use crate::application::cloud_import::ACCOUNT_LOOKUP_TIMEOUT;
#[cfg(not(feature = "meshy-cloud"))]
use crate::domain::refusal::{Refusal, RefusalKind};
#[cfg(feature = "meshy-cloud")]
use crate::presentation::cli::open_in_browser;
#[cfg(feature = "meshy-cloud")]
use crate::presentation::output::error_envelope;

#[derive(Debug, Subcommand)]
pub(crate) enum AuthAction {
    /// Sign in to Meshy using OAuth 2.1 (PKCE loopback or --device flow).
    Login {
        /// Use OAuth 2.0 Device Authorization Grant for headless/SSH terminals.
        #[arg(long)]
        device: bool,
        /// Meshy cloud region (`global` or `cn`).
        #[arg(long, default_value = "global", value_parser = ["global", "cn"])]
        region: String,
    },
    /// Show the sign-in stored on this computer: region, expiry, and credential source (never prints tokens).
    Status {
        /// Also ask Meshy for the account's email and plan. Renews an expiring sign-in first.
        #[arg(long)]
        verify: bool,
        /// Region to ask (`global` or `cn`); by default the one of the stored sign-in.
        #[arg(long, value_parser = ["global", "cn"], requires = "verify")]
        region: Option<String>,
    },
    /// Clear stored Meshy OAuth credentials.
    Logout,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AssetsAction {
    /// List assets on your Meshy account via Hosted MCP.
    List {
        /// Asset category (`models` or `images`).
        #[arg(long, value_parser = ["models", "images"])]
        kind: Option<String>,
        /// Show only one group of models (`--kind models`). There is no text search.
        #[arg(long, value_parser = ["all", "untextured", "textured", "animation"])]
        filter: Option<String>,
        /// 1-based page number.
        #[arg(long)]
        page: Option<u32>,
        /// Number of items per page.
        #[arg(long)]
        page_size: Option<u32>,
        /// Override cloud region (`global` or `cn`).
        #[arg(long, value_parser = ["global", "cn"])]
        region: Option<String>,
    },
}

#[cfg(not(feature = "meshy-cloud"))]
fn cloud_feature_disabled(command: &str) -> anyhow::Error {
    let build_kind = if cfg!(feature = "gateway") {
        "compiled without the `meshy-cloud` feature"
    } else {
        "a client-only build compiled without the `meshy-cloud` feature"
    };
    Refusal::new(
        RefusalKind::Unavailable,
        "feature_disabled",
        format!(
            "`meshy-dcc {command}` is not available in this build ({build_kind}); \
             use a build with the `meshy-cloud` feature enabled for Meshy Cloud OAuth and Hosted MCP"
        ),
    )
    .into()
}

pub(crate) async fn run_auth(action: AuthAction) -> anyhow::Result<Value> {
    #[cfg(not(feature = "meshy-cloud"))]
    {
        let _ = action;
        Err(cloud_feature_disabled("auth"))
    }

    #[cfg(feature = "meshy-cloud")]
    {
        let store = TokenStore::default_store();
        match action {
            AuthAction::Login { device, region } => {
                let region = Region::from_str(&region)?;
                let profile = CloudProfile::from_env(region);
                let auth = AuthManager::new(store.clone(), profile)?;

                if device {
                    let creds = auth
                        .login_device_flow(|prompt| {
                            eprintln!("Open this URL to sign in: {}", prompt.verification_uri);
                            if let Some(ref complete) = prompt.verification_uri_complete {
                                eprintln!("Direct link: {complete}");
                            }
                            eprintln!("Enter code: {}", prompt.user_code);
                        })
                        .await?;
                    Ok(json!({
                        "signed_in": true,
                        "flow": "device",
                        "region": creds.region,
                        "issuer": creds.issuer,
                        "mcp_resource": creds.mcp_resource,
                        "expires_at": creds.expires_at,
                        "generation": creds.generation,
                    }))
                } else {
                    let creds = auth
                        .login_authorization_code(|authorize_url| {
                            let opened = open_in_browser(authorize_url);
                            if opened {
                                eprintln!("Opened browser for Meshy sign-in.");
                            }
                            eprintln!("If the browser did not open, visit:\n{authorize_url}");
                        })
                        .await?;
                    Ok(json!({
                        "signed_in": true,
                        "flow": "authorization_code_pkce",
                        "region": creds.region,
                        "issuer": creds.issuer,
                        "mcp_resource": creds.mcp_resource,
                        "expires_at": creds.expires_at,
                        "generation": creds.generation,
                    }))
                }
            }
            AuthAction::Status { verify: false, .. } => {
                let stored = store.status(true)?;
                let mut status = serde_json::to_value(&stored)?;
                if stored.signed_in {
                    status["account_hint"] = json!(
                        "Run `meshy-dcc auth status --verify` to ask Meshy for the account's \
                         email and plan."
                    );
                }
                Ok(status)
            }
            AuthAction::Status {
                verify: true,
                region,
            } => {
                let profile = CloudProfile::from_env(named_or_stored_region(region, &store)?);
                verified_status(AuthManager::new(store, profile)?).await
            }
            AuthAction::Logout => {
                let removed = store.clear().await?;
                Ok(json!({
                    "signed_in": false,
                    "cleared": removed,
                    "store_path": store.auth_path(),
                }))
            }
        }
    }
}

#[cfg(feature = "meshy-cloud")]
fn named_or_stored_region(named: Option<String>, store: &TokenStore) -> anyhow::Result<Region> {
    Ok(match named {
        Some(raw) => Region::from_str(&raw)?,
        None => stored_region(store),
    })
}

/// The region of the stored sign-in, also one Meshy no longer accepts.
#[cfg(feature = "meshy-cloud")]
fn stored_region(store: &TokenStore) -> Region {
    store
        .load()
        .ok()
        .flatten()
        .map(|stored| stored.region())
        .unwrap_or(Region::Global)
}

/// `auth status --verify`: the stored sign-in, with the account Meshy says it is:
/// `account` (`email`, `plan`), or `account_error` when Meshy could not be
/// asked. The command succeeds either way, and a sign-in that could not be
/// renewed now stays as it was.
#[cfg(feature = "meshy-cloud")]
async fn verified_status(auth: AuthManager) -> anyhow::Result<Value> {
    let store = auth.store().clone();
    let before = store.status(true)?;
    if !before.signed_in {
        return Ok(serde_json::to_value(before)?);
    }
    let account = HostedMcpClient::new(Arc::new(auth.without_recording_failed_refresh()))
        .for_session(before.session.clone())
        .with_call_timeout(ACCOUNT_LOOKUP_TIMEOUT)
        .get_account()
        .await;
    // The call may have renewed the sign-in, or found that Meshy no longer
    // accepts it.
    let mut status = serde_json::to_value(store.status(true)?)?;
    match account {
        Ok(account) => status["account"] = serde_json::to_value(account)?,
        Err(err) => {
            let error = error_envelope(&err.into()).error;
            status["account_error"] = json!({"code": error.code, "message": error.message});
        }
    }
    Ok(status)
}

pub(crate) async fn run_assets(action: AssetsAction) -> anyhow::Result<Value> {
    #[cfg(not(feature = "meshy-cloud"))]
    {
        let _ = action;
        Err(cloud_feature_disabled("assets"))
    }

    #[cfg(feature = "meshy-cloud")]
    match action {
        AssetsAction::List {
            kind,
            filter,
            page,
            page_size,
            region,
        } => {
            let store = TokenStore::default_store();
            let profile = CloudProfile::from_env(named_or_stored_region(region, &store)?);
            let auth = Arc::new(AuthManager::new(store, profile)?);
            let mcp = HostedMcpClient::new(auth);
            let result = mcp
                .list_tasks(kind.as_deref(), filter.as_deref(), page, page_size)
                .await?;
            Ok(result)
        }
    }
}
