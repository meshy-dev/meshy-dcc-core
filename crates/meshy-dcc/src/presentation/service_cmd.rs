//! CLI subcommand for `meshy-dcc service install | status | uninstall`.

use std::path::PathBuf;

use clap::Subcommand;
#[cfg(feature = "gateway")]
use meshy_dcc_gateway_ensure::open_apps::{APPS_OPEN, AppsOpen, RETRY_COMMAND};
use serde_json::Value;

use crate::application::service;

#[derive(Debug, Subcommand)]
pub(crate) enum ServiceAction {
    /// Install the background gateway service and register the `meshy-dcc://` URL handler.
    Install {
        /// Print the OS installation plan without modifying the system.
        #[arg(long)]
        dry_run: bool,
        /// macOS: set up from the Meshy DCC app at this path. Its binaries are
        /// copied to ~/.local/bin (unless the same or a newer version is there)
        /// and the app handles meshy-dcc:// links. The app runs this itself.
        #[arg(long, value_name = "PATH")]
        app: Option<PathBuf>,
    },
    /// Inspect whether the background gateway service and `meshy-dcc://` URL handler are installed.
    Status,
    /// Uninstall the background gateway service and unregister the `meshy-dcc://` URL handler.
    Uninstall {
        /// Print what would be removed without modifying the system.
        #[arg(long)]
        dry_run: bool,
    },
}

pub(crate) async fn run(action: ServiceAction, base_url: &str) -> anyhow::Result<Value> {
    match action {
        ServiceAction::Install { dry_run, app } => {
            #[cfg(not(feature = "gateway"))]
            {
                let _ = (dry_run, app, base_url);
                Err(crate::domain::refusal::Refusal::new(
                    crate::domain::refusal::RefusalKind::Unavailable,
                    "feature_disabled",
                    "`meshy-dcc service install` is not available in this client-only build \
                     (compiled without the `gateway` feature); install the desktop Multi-Call \
                     build to register the local background gateway service",
                )
                .into())
            }
            #[cfg(feature = "gateway")]
            {
                let from_app = app.is_some();
                install(service::InstallOptions { dry_run, app }, base_url)
                    .await
                    .map_err(|error| match error.downcast::<AppsOpen>() {
                        Ok(open) if from_app => AppsOpen {
                            retry: "open Meshy DCC again",
                            ..open
                        }
                        .into(),
                        Ok(open) => open.into(),
                        Err(error) => error,
                    })
            }
        }
        ServiceAction::Status => service::service_status().await,
        ServiceAction::Uninstall { dry_run } => service::uninstall_service(dry_run),
    }
}

#[cfg(feature = "gateway")]
async fn install(options: service::InstallOptions, base_url: &str) -> anyhow::Result<Value> {
    #[cfg(target_os = "macos")]
    if !options.dry_run {
        service::check_open_apps(&options, base_url).await?;
    }
    let mut value = service::install_service(&options)?;
    if value["status"] == "installed" {
        let restart = restart_onto_this_install(base_url, &value).await;
        // An app opened after the check above.
        if restart["reason"] == APPS_OPEN {
            return Err(AppsOpen {
                apps: serde_json::from_value(restart["processes"].clone())?,
                retry: RETRY_COMMAND,
            }
            .into());
        }
        value["gateway_restart"] = restart;
    }
    Ok(value)
}

/// Keep dry-run plans and status queries detailed.
pub(crate) fn install_summary(result: &Value) -> Option<String> {
    if result["status"] == "links_only" {
        return result["message"].as_str().map(str::to_owned);
    }
    if result["status"] != "installed" {
        return None;
    }
    let startup = &result["gateway_restart"];
    let detail = match startup["status"].as_str() {
        Some("started" | "restarted" | "not_needed") => "Meshy DCC is running.",
        _ => startup["message"]
            .as_str()
            .unwrap_or("Could not confirm startup. Run `meshy-dcc gateway status` to check."),
    };
    Some(format!(
        "Registered the background service and meshy-dcc:// links. {detail}"
    ))
}

/// A standalone gateway of another version (an earlier install's, say) still
/// holds the port after `service install`; restart it onto what was just
/// installed, persistent like the service, so links and Send To from the
/// website reach this version. The Meshy DCC app's setup restarts onto the copy
/// in `~/.local/bin`; a CLI install onto the server next to this CLI. A gateway
/// an app hosts, or one already at that version, is left alone.
#[cfg(feature = "gateway")]
async fn restart_onto_this_install(base_url: &str, installed: &Value) -> Value {
    let runtime = &installed["runtime"];
    let (target, server) = if runtime.is_object() {
        let target = match runtime["action"].as_str() {
            Some("keep_installed") => runtime["installed_version"].as_str(),
            _ => runtime["bundled_version"].as_str(),
        };
        let server = runtime["to_dir"]
            .as_str()
            .map(|dir| PathBuf::from(dir).join(service::RUNTIME_BINARIES[0]));
        (target, server)
    } else {
        (Some(env!("CARGO_PKG_VERSION")), None)
    };
    crate::application::update::restart_local_gateway_with(base_url, target, server, true).await
}

#[cfg(all(test, feature = "gateway"))]
mod install_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn human_install_output_is_short_and_reports_startup_failures() {
        let mut result = json!({"status":"installed","gateway_restart":{"status":"started"}});
        let summary = install_summary(&result).unwrap();
        assert!(summary.contains("running"));
        assert!(summary.contains("meshy-dcc://"));
        assert!(!summary.contains('{'));
        result["gateway_restart"] = json!({"status":"failed","message":"Timed out"});
        assert!(install_summary(&result).unwrap().contains("Timed out"));
        assert!(install_summary(&json!({"status":"dry_run"})).is_none());
        let links_only = json!({"status":"links_only","message":"No systemd."});
        assert_eq!(install_summary(&links_only).unwrap(), "No systemd.");
    }
}

#[cfg(all(test, not(feature = "gateway")))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn client_only_service_install_refuses_without_writing_os_config() {
        let err = run(
            ServiceAction::Install {
                dry_run: false,
                app: None,
            },
            "http://127.0.0.1:19765",
        )
        .await
        .expect_err("client-only build must refuse service install");
        let refusal = err
            .downcast_ref::<crate::domain::refusal::Refusal>()
            .expect("structured refusal");
        assert_eq!(refusal.reason, "feature_disabled");
        assert!(
            refusal.message.contains("client-only"),
            "{}",
            refusal.message
        );
    }
}
