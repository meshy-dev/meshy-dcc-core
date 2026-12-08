//! CLI subcommands for `meshy-dcc auth` and `meshy-dcc assets`.

use std::str::FromStr;
use std::sync::Arc;

use clap::Subcommand;
use meshy_dcc_cloud::{AuthManager, CloudProfile, HostedMcpClient, Region, TokenStore};
use serde_json::{Value, json};

use crate::presentation::cli::open_in_browser;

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
    /// Show current sign-in state, region, expiry, and credential source (never prints tokens).
    Status,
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
        /// Optional filter string passed through to Hosted MCP `list_tasks`.
        #[arg(long)]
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

pub(crate) async fn run_auth(action: AuthAction) -> anyhow::Result<Value> {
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
        AuthAction::Status => {
            let status = store.status(true)?;
            Ok(serde_json::to_value(status)?)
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

pub(crate) async fn run_assets(action: AssetsAction) -> anyhow::Result<Value> {
    match action {
        AssetsAction::List {
            kind,
            filter,
            page,
            page_size,
            region,
        } => {
            let store = TokenStore::default_store();
            let resolved_region = match region {
                Some(raw) => Region::from_str(&raw)?,
                None => store
                    .load()
                    .ok()
                    .flatten()
                    .map(|stored| stored.region())
                    .unwrap_or(Region::Global),
            };
            let profile = CloudProfile::from_env(resolved_region);
            let auth = Arc::new(AuthManager::new(store, profile)?);
            let mcp = HostedMcpClient::new(auth);
            let result = mcp
                .list_tasks(kind.as_deref(), filter.as_deref(), page, page_size)
                .await?;
            Ok(result)
        }
    }
}
