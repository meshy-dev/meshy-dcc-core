use std::path::PathBuf;

use crate::cli::{SubCmd, UpdateAction};

pub const DEFAULT_SERVER_BINARY_NAME: &str = "meshy-dcc-server";
pub const MULTICALL_CLI_BINARY_NAME: &str = "meshy-dcc";

/// Whether this launch applies a staged server update first. Every launch
/// path does, the standalone gateway included, except `update` itself, which
/// runs from the binary installed now, and a gateway that a status command
/// (`meshy-dcc list`, `health`) started and asked to leave the update: the
/// next command that acts updates the CLI and the server together. Only the
/// `gateway` subcommand honours that request, so a sidecar in a DCC host the
/// gateway launched still applies its own update.
pub(crate) fn applies_staged_update_at_startup(
    command: Option<&SubCmd>,
    left_by_parent: bool,
) -> bool {
    let update = matches!(command, Some(SubCmd::Update { .. }));
    !update && (!left_by_parent || !runs_gateway(command))
}

#[cfg(feature = "gateway-daemon")]
fn runs_gateway(command: Option<&SubCmd>) -> bool {
    matches!(command, Some(SubCmd::Gateway(_)))
}

#[cfg(not(feature = "gateway-daemon"))]
fn runs_gateway(_command: Option<&SubCmd>) -> bool {
    false
}

pub(crate) async fn run_update_cmd(
    gateway_port: u16,
    action: UpdateAction,
    binary_name: &str,
) -> anyhow::Result<()> {
    let gateway_url = format!("http://127.0.0.1:{gateway_port}");

    match action {
        UpdateAction::Check {
            binary,
            current_version,
        } => {
            let binary_name = binary.unwrap_or_else(|| binary_name.to_string());
            let current_version = current_version
                .unwrap_or_else(|| meshy_dcc_updater::meshy_release::PRODUCT_VERSION.to_string());
            let updater =
                meshy_dcc_updater::Updater::new(&gateway_url, &binary_name, &current_version);
            let info = updater.check_update().await?;
            println!("{}", serde_json::to_string_pretty(&info)?);
        }
        UpdateAction::Apply => stage_server_update(&gateway_url, binary_name).await?,
    }
    Ok(())
}

async fn stage_server_update(gateway_url: &str, binary_name: &str) -> anyhow::Result<()> {
    let updater =
        meshy_dcc_updater::Updater::new(gateway_url, binary_name, env!("CARGO_PKG_VERSION"));
    let info = updater.check_update().await?;
    if !info.update_available {
        print_up_to_date(&info)?;
        return Ok(());
    }
    let downloaded = updater.download_verified_update(&info).await?;
    meshy_dcc_updater::Updater::stage_verified_update(
        downloaded.path(),
        updater.binary_name(),
        downloaded.sha256(),
    )?;
    print_staged(&info, &[downloaded.path().to_path_buf()])?;
    Ok(())
}

fn print_up_to_date(info: &meshy_dcc_updater::UpdateInfo) -> anyhow::Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "status": "up-to-date",
            "current_version": info.current_version,
            "latest_version": info.latest_version,
            "message": "Already running the latest version."
        }))?
    );
    Ok(())
}

fn print_staged(
    info: &meshy_dcc_updater::UpdateInfo,
    downloaded: &[PathBuf],
) -> anyhow::Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "status": "staged",
            "current_version": info.current_version,
            "latest_version": info.latest_version,
            "staged_at": downloaded.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>(),
            "message": "Update downloaded and staged. Restart the server to apply it.",
        }))?
    );
    Ok(())
}

const RELAUNCH_GUARD_ENV: &str = "MESHY_DCC_UPDATE_JUST_APPLIED";

/// Apply a staged update and report whether the process must re-exec.
pub(crate) fn apply_staged_update(binary_name: &str) -> anyhow::Result<bool> {
    if std::env::var(RELAUNCH_GUARD_ENV).ok().as_deref() == Some("1") {
        return Ok(false);
    }
    if apply_staged_update_for_slot(binary_name)? {
        return Ok(true);
    }
    // A Multi-Call binary launched through a legacy standalone `meshy-dcc-server`
    // copy on disk checks `meshy-dcc` first (which covers symlinks to `meshy-dcc`),
    // then falls back to any update staged specifically for that `meshy-dcc-server`
    // executable path during a transitional dual-binary upgrade.
    if binary_name != DEFAULT_SERVER_BINARY_NAME {
        return apply_staged_update_for_slot(DEFAULT_SERVER_BINARY_NAME);
    }
    Ok(false)
}

fn apply_staged_update_for_slot(binary_name: &str) -> anyhow::Result<bool> {
    match meshy_dcc_updater::Updater::apply_staged_update(binary_name) {
        Ok(true) => {
            tracing::info!("staged server update applied; restarting into the new executable");
            Ok(true)
        }
        Ok(false) => Ok(false),
        Err(
            meshy_dcc_updater::UpdateError::LegacyUnsignedStage
            | meshy_dcc_updater::UpdateError::RejectedStagedUpdate { .. },
        ) => {
            tracing::warn!("refused and quarantined an untrusted staged server update");
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

/// Run the just-installed executable in place of this process, with the
/// exact current arguments. Returns only when it could not be started.
pub(crate) fn restart_after_update() -> anyhow::Result<()> {
    let error = meshy_dcc_updater::relaunch_current_exe(&[(RELAUNCH_GUARD_ENV, "1")]);
    anyhow::bail!("could not start the updated server executable: {error}")
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::applies_staged_update_at_startup;
    use crate::cli::Args;

    fn command(argv: &[&str]) -> Args {
        Args::try_parse_from(std::iter::once("meshy-dcc-server").chain(argv.iter().copied()))
            .unwrap()
    }

    #[test]
    fn a_gateway_started_by_a_status_command_leaves_the_staged_update() {
        let gateway = command(&["gateway", "--port", "29999"]);
        assert!(applies_staged_update_at_startup(
            gateway.command.as_ref(),
            false
        ));
        assert!(!applies_staged_update_at_startup(
            gateway.command.as_ref(),
            true
        ));

        // A sidecar that inherited the request still applies its update.
        let root = command(&["--app", "maya"]);
        assert!(applies_staged_update_at_startup(
            root.command.as_ref(),
            true
        ));

        let update = command(&["update", "check"]);
        assert!(!applies_staged_update_at_startup(
            update.command.as_ref(),
            false
        ));
    }
}
