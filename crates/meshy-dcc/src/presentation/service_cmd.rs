//! CLI subcommand for `meshy-dcc service install | status | uninstall`.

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

pub(crate) fn run(action: ServiceAction) -> anyhow::Result<Value> {
    match action {
        ServiceAction::Install { dry_run } => service::install_service(dry_run),
        ServiceAction::Status => service::service_status(),
        ServiceAction::Uninstall { dry_run } => service::uninstall_service(dry_run),
    }
}
