//! CLI subcommand for `meshy-dcc service install | status | uninstall`.

use std::path::PathBuf;

use clap::Subcommand;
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
            let from_app = app.is_some();
            let mut value = service::install_service(&service::InstallOptions { dry_run, app })?;
            if from_app && !dry_run {
                value["gateway_restart"] = restart_onto_installed_copy(base_url, &value).await;
            }
            Ok(value)
        }
        ServiceAction::Status => service::service_status(),
        ServiceAction::Uninstall { dry_run } => service::uninstall_service(dry_run),
    }
}

/// After the app's setup, a standalone gateway of another version (an earlier
/// CLI install's, say) still holds the port; restart it onto the installed
/// copy so links and Send To reach the version just installed. A gateway an
/// app hosts, or one already at that version, is left alone.
async fn restart_onto_installed_copy(base_url: &str, installed: &Value) -> Value {
    let runtime = &installed["runtime"];
    let target = match runtime["action"].as_str() {
        Some("keep_installed") => runtime["installed_version"].as_str(),
        _ => runtime["bundled_version"].as_str(),
    };
    let server = runtime["to_dir"]
        .as_str()
        .map(|dir| PathBuf::from(dir).join(service::RUNTIME_BINARIES[0]));
    crate::application::update::restart_local_gateway_with(base_url, target, server).await
}
