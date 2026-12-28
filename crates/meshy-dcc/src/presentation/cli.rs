use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use clap::Parser;
use meshy_dcc_updater::leave_staged;
use serde_json::Value;

use super::output::{
    ExitCode, OutputFormat, OutputWriter, error_envelope, failure_envelope, to_json,
};

use crate::application::adapter_import;
use crate::application::call_attribution::{
    attach_agent_session_id, attach_batch_agent_session_id,
};
use crate::application::client::MeshyDccClient;
use crate::application::control_plane::DccControlPlane;
use crate::application::doctor::{DoctorContext, run_doctor};
use crate::application::gateway_ensure;
use crate::application::gateway_profile;
use crate::application::marketplace::check_marketplace_updates;
use crate::application::marketplace::new_service;
use crate::domain::install::InstallRequest;
use crate::domain::rest::{
    Endpoint, ReloadSkillsRequest, SearchRequest, StatsRequest, StopInstanceRequest,
    WaitReadyRequest,
};
use crate::domain::start_instance::{CATEGORY_INVALID_INPUT, Invocation, StartInstanceRequest};
use crate::infra::http::HttpGateway;

mod cli_args;
mod dcc_types_output;
mod gateway_cmd;
mod image_artifacts;
mod job_progress;
mod lint;
mod marketplace_output;
mod record_replay;
mod transport_args;
mod ui_control;
mod ui_control_output;

#[cfg(test)]
use image_artifacts::{BASE64_STANDARD, MATERIALIZED_IMAGE_PLACEHOLDER, prune_image_artifacts};
use image_artifacts::{default_image_artifact_root, materialize_call_images};
use job_progress::JobProgressReporter;
use marketplace_output::reload_marketplace_value;
use record_replay::run_record_replay;
use transport_args::TransportArgs;
use ui_control_output::compact_ui_control_result;

use cli_args::{
    CatalogAction, GatewayAction, GatewayDaemonAction, build_load_skill_request,
    command_has_configured_timeout_env, command_has_distinct_per_timeout, endpoint_for_mcp,
    parse_json_object, parse_marketplace_target, parse_output_format, read_batch_request,
    read_call_arguments, resolve_query,
};
pub(crate) use cli_args::{Command, UiControlAction, UiControlArgs};
use gateway_cmd::{ensure_gateway_for_command, run_gateway_cmd};

use super::marketplace_cmd::{self, MarketplaceAction};
use super::update_cmd::UpdateAction;

const DEFAULT_BASE_URL: &str = "http://127.0.0.1:19765";
const DEFAULT_SMOKE_TIMEOUT_SECS: u64 = 5;

/// The local gateway URL when no `--base-url` or remote profile is chosen:
/// `MESHY_DCC_GATEWAY_PORT`, the port adapters and `meshy-dcc gateway`
/// already use, else 19765.
fn default_base_url(gateway_port: Option<&str>) -> String {
    gateway_port
        .and_then(|port| port.trim().parse::<u16>().ok())
        .filter(|port| *port != 0)
        .map_or_else(
            || DEFAULT_BASE_URL.to_string(),
            |port| format!("http://127.0.0.1:{port}"),
        )
}

fn command_endpoint(
    command: &Command,
    target: &gateway_profile::GatewayTarget,
    base_url: Option<&str>,
    default_endpoint: &str,
) -> Endpoint {
    // Login services run locally even when DCC calls use a remote profile. On
    // Linux and macOS they name their port, so one set in this shell is not
    // their own.
    if matches!(command, Command::Service { .. }) {
        return Endpoint::new(match cfg!(any(target_os = "linux", target_os = "macos")) {
            true => DEFAULT_BASE_URL,
            false => default_endpoint,
        });
    }
    target.endpoint_or_default(
        base_url
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(default_endpoint),
    )
}

const DEFAULT_CALL_TIMEOUT_SECS: u64 = 30;
const DEFAULT_WAIT_READY_TIMEOUT_SECS: u64 = 30;
const DEFAULT_START_INSTANCE_TIMEOUT_SECS: u64 = 300;

// The updater's `meshy-dcc` release always contains the embedded gateway.
// Client-only builds use the same executable name but a different channel.
const DESKTOP_UPDATES_SUPPORTED: bool = cfg!(feature = "gateway");

#[cfg(feature = "gateway")]
const CLI_VERSION_STRING: &str = meshy_dcc_updater::meshy_release::PRODUCT_VERSION;
#[cfg(not(feature = "gateway"))]
const CLI_VERSION_STRING: &str = concat!(env!("CARGO_PKG_VERSION"), " (client-only)");

#[derive(Debug, Parser)]
#[command(name = "meshy-dcc", about, version = CLI_VERSION_STRING)]
pub struct Args {
    #[arg(long, global = true, env = "MESHY_DCC_BASE_URL")]
    base_url: Option<String>,
    /// Select a gateway profile. `local` bypasses the gateway and reads the local
    /// FileRegistry directly; it is a diagnostic path, not the agent path.
    #[arg(long, global = true, env = "MESHY_DCC_GATEWAY_PROFILE")]
    gateway: Option<String>,
    /// Disable the default local gateway auto-start before agent control commands.
    #[arg(
        long,
        env = "MESHY_DCC_CLI_NO_AUTO_GATEWAY",
        default_value = "false",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    no_auto_gateway: bool,
    /// Agent-control calls already go through the gateway unless `--gateway local`
    /// is given; this flag is kept so existing invocations keep working.
    #[arg(
        long,
        global = true,
        env = "MESHY_DCC_CLI_REQUIRE_GATEWAY",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value = "false",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    require_gateway: bool,
    /// Task-scoped stats identifier written to _meta.agent_context.session_id on calls.
    #[arg(long, global = true, env = "MESHY_DCC_AGENT_SESSION_ID")]
    agent_session_id: Option<String>,
    /// Explicit gateway binary for auto-start. Defaults to discovery/cache/current CLI fallback.
    #[arg(long, env = "MESHY_DCC_GATEWAY_BIN")]
    auto_gateway_bin: Option<PathBuf>,
    /// Seconds to wait for an auto-started gateway to become healthy. Long
    /// enough for the port to leave TCP TIME_WAIT after a previous gateway;
    /// the wait ends early if the gateway process exits.
    #[arg(
        long,
        env = "MESHY_DCC_CLI_AUTO_GATEWAY_TIMEOUT_SECS",
        default_value = "90"
    )]
    auto_gateway_timeout_secs: u64,
    /// Output format: human, json, ndjson, or toon. Auto-detects from TTY when omitted.
    #[arg(
        long,
        global = true,
        env = "MESHY_DCC_OUTPUT",
        value_parser = parse_output_format
    )]
    output: Option<OutputFormat>,
    /// Non-interactive mode: zero prompts, missing input fails immediately (exit code 2).
    #[arg(
        long,
        global = true,
        env = "MESHY_DCC_NON_INTERACTIVE",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    non_interactive: bool,
    /// Global timeout in seconds for all operations.
    #[arg(long, global = true, env = "MESHY_DCC_TIMEOUT_SECS")]
    timeout_secs: Option<u64>,
    #[command(flatten)]
    transport: TransportArgs,
    #[command(subcommand)]
    command: Command,
}

pub async fn run() -> anyhow::Result<()> {
    // Keep legacy staged-update quarantine before clap's --version/--help exit,
    // while valid status and diagnostic commands leave any staged update,
    // legacy ones included, for the next command that acts, and ask the
    // helpers they start to do the same.
    let parsed = Args::try_parse();
    let leave_updates = !DESKTOP_UPDATES_SUPPORTED
        || matches!(&parsed, Ok(args) if leaves_staged_update_alone(&args.command));
    if leave_updates {
        leave_staged::leave_in_place();
    }
    let helper = leave_staged::requested_by_parent() && is_staged_update_helper(&parsed);
    if !leave_updates && !helper && apply_staged_update() {
        let error =
            meshy_dcc_updater::relaunch_current_exe(&[("MESHY_DCC_UPDATE_JUST_APPLIED", "1")]);
        anyhow::bail!("could not start the updated meshy-dcc: {error}");
    }
    let args = parsed.unwrap_or_else(|error| error.exit());
    let format = output_format(&args.command, args.output);
    if let Err(error) = Box::pin(run_with_args(args)).await {
        // An interrupt cancelling the command's imports ends it as cancelled.
        if crate::application::cloud_import::interrupted() {
            std::future::pending::<()>().await;
        }
        let envelope = error_envelope(&error);
        let exit_code = envelope.error.exit_code;
        OutputWriter::new(format.unwrap_or(OutputFormat::Human)).write_error(&envelope)?;
        std::process::exit(exit_code);
    }
    Ok(())
}

fn is_read_only_inspection(command: &Command) -> bool {
    matches!(
        command,
        Command::Software { .. }
            | Command::ActiveWork { .. }
            | Command::PrepareAdapter { execute: false, .. }
    )
}

/// Status and diagnostic commands that leave a staged update alone. Applying
/// one replaces the binary and restarts it, which checking on the install must
/// never trigger: the next command that acts (`call`, `start-instance`,
/// `install`, `gateway start`, ...) applies it. This governs update
/// application only. Unlike [`is_read_only_inspection`] these still run the
/// normal command path, which may write (a local `list` evicts dead registry
/// rows; `list` and `health` auto-start the gateway).
fn leaves_staged_update_alone(command: &Command) -> bool {
    is_read_only_inspection(command)
        || matches!(
            command,
            Command::Doctor { .. }
                | Command::List
                | Command::DccTypes { .. }
                | Command::Health
                | Command::Gateway {
                    action: Some(
                        GatewayAction::Status(_)
                            | GatewayAction::Daemon {
                                action: GatewayDaemonAction::Status(_),
                            }
                    ),
                    ..
                }
        )
}

/// The invocations a status or diagnostic command starts as helpers: the
/// `--version` probe, the background update check and a gateway. Only they
/// honour its request to leave a staged update; a command that acts applies
/// the update even when it inherited the request (from a gateway that runs
/// it for its update button, say).
fn is_staged_update_helper(parsed: &Result<Args, clap::Error>) -> bool {
    match parsed {
        Err(error) => error.kind() == clap::error::ErrorKind::DisplayVersion,
        Ok(args) => match &args.command {
            Command::Gateway { action: None, .. } => true,
            Command::Update {
                action: UpdateAction::Check { .. },
            } => crate::application::update::is_background_refresh(),
            _ => false,
        },
    }
}

/// The registry directory `command` names with `--registry-dir` (for the
/// gateway daemon also `MESHY_DCC_REGISTRY_DIR`).
fn explicit_registry_dir(command: &Command) -> Option<PathBuf> {
    let start = |args: &cli_args::GatewayStartArgs| args.registry_dir.clone();
    match command {
        Command::Doctor { registry_dir, .. } => registry_dir.clone(),
        Command::Gateway {
            action: None,
            daemon,
        } => daemon.registry_dir.clone(),
        Command::Gateway {
            action: Some(action),
            ..
        } => match action {
            GatewayAction::Ensure(args) | GatewayAction::Start(args) => start(args),
            GatewayAction::Restart(args) => start(&args.start),
            GatewayAction::Stop(args) => args.registry_dir.clone(),
            GatewayAction::Status(args) => args.registry_dir.clone(),
            GatewayAction::Daemon { action } => match action {
                GatewayDaemonAction::Start(args) => start(args),
                GatewayDaemonAction::Restart(args) => start(&args.start),
                GatewayDaemonAction::Stop(args) => args.registry_dir.clone(),
                GatewayDaemonAction::Status(args) => args.registry_dir.clone(),
            },
            GatewayAction::Register { .. } | GatewayAction::List | GatewayAction::Set { .. } => {
                None
            }
        },
        _ => None,
    }
}

fn output_format(command: &Command, output: Option<OutputFormat>) -> Result<OutputFormat, String> {
    match command {
        Command::Feedback(args) => args.resolve_output(output),
        Command::Install { json: true, .. }
        | Command::Software { json: true, .. }
        | Command::PrepareAdapter { json: true, .. }
        | Command::ActiveWork { json: true, .. } => Ok(OutputFormat::Json),
        _ => Ok(output.unwrap_or_else(OutputFormat::auto_detect)),
    }
}

/// Commands an agent runs dozens of times per task. They never wait on the
/// network for the marketplace check; other commands still show its notice.
/// The CLI update notice stays on: it reads a cache and refreshes it in a
/// detached process.
fn is_hot_command(command: &Command) -> bool {
    matches!(
        command,
        Command::Call { .. }
            | Command::CallBatch { .. }
            | Command::Search { .. }
            | Command::Describe { .. }
            | Command::List
            | Command::LoadSkill { .. }
    )
}

fn apply_staged_update() -> bool {
    // Apply any staged binary update before running commands (CLI restart
    // is the user's next invocation after `update apply`). The updater
    // leaves a package-managed binary alone.
    match meshy_dcc_updater::Updater::apply_staged_update(
        crate::application::update::CLI_BINARY_NAME,
    ) {
        Ok(true) => {
            eprintln!("info: staged binary update applied; restarting");
            true
        }
        Ok(false) => false,
        Err(e) => {
            eprintln!("warning: failed to apply staged binary update: {e}");
            false
        }
    }
}

/// Parse repeatable `--adapter-python <dcc_type>=<python>` values.
fn parse_adapter_python(raw: &[String]) -> anyhow::Result<BTreeMap<String, PathBuf>> {
    let mut parsed = BTreeMap::new();
    for entry in raw {
        let (dcc_type, python) = entry.split_once('=').context(
            "--adapter-python expects <dcc_type>=<python>, e.g. maya=/usr/autodesk/maya2026/bin/mayapy",
        )?;
        let dcc_type = dcc_type.trim();
        let python = python.trim();
        if dcc_type.is_empty() || python.is_empty() {
            anyhow::bail!(
                "--adapter-python expects <dcc_type>=<python> with both sides non-empty, got '{entry}'"
            );
        }
        parsed.insert(dcc_type.to_ascii_lowercase(), PathBuf::from(python));
    }
    Ok(parsed)
}

/// Hand `url` to the system browser; false when that could not be started.
pub(crate) fn open_in_browser(url: &str) -> bool {
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        // `start` would need cmd.exe quoting; the URL handler takes it as is.
        let mut command = std::process::Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        std::process::Command::new("xdg-open")
    };
    command
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

async fn run_with_args(args: Args) -> anyhow::Result<()> {
    let Args {
        base_url,
        gateway,
        no_auto_gateway,
        require_gateway,
        agent_session_id,
        auto_gateway_bin,
        auto_gateway_timeout_secs,
        output,
        non_interactive,
        timeout_secs: global_timeout_secs,
        transport: transport_args,
        command,
    } = args;

    // Refuse before any gateway probe, auto-start, or background work.
    let explicit_update_command = matches!(&command, Command::Update { .. });
    if !DESKTOP_UPDATES_SUPPORTED && explicit_update_command {
        return Err(crate::domain::refusal::Refusal::new(
            crate::domain::refusal::RefusalKind::Unavailable,
            "feature_disabled",
            "Desktop updates are unavailable in this client-only build. Check for and install \
             updates through the original installation channel, or rebuild from source with \
             the same Cargo features.",
        )
        .into());
    }

    // Inspections bypass update, Skill refresh and telemetry writes as well as gateway auto-start.
    if is_read_only_inspection(&command) {
        let value = match &command {
            Command::Software { catalog, .. } => {
                meshy_dcc_lifecycle::application::install::observe_software(catalog.as_deref())?
            }
            Command::PrepareAdapter {
                dcc_type,
                dcc_path,
                catalog,
                ..
            } => {
                Box::pin(meshy_dcc_lifecycle::application::install::prepare_adapter(
                    dcc_type,
                    dcc_path.clone(),
                    catalog.as_deref(),
                    false,
                ))
                .await?
            }
            Command::ActiveWork {
                agent_name,
                session_id,
                turn_id,
                ..
            } => {
                let default_endpoint =
                    default_base_url(std::env::var("MESHY_DCC_GATEWAY_PORT").ok().as_deref());
                Box::pin(
                    meshy_dcc_lifecycle::application::lifecycle::inspect_active_work(
                        &gateway_ensure::default_registry_dir()?,
                        base_url.as_deref().unwrap_or(&default_endpoint),
                        &meshy_dcc_models::CallerFilter {
                            agent_name: agent_name.clone(),
                            session_id: session_id.clone(),
                            turn_id: turn_id.clone(),
                        },
                    ),
                )
                .await
            }
            _ => unreachable!(),
        };
        return OutputWriter::new(output_format(&command, output).map_err(anyhow::Error::msg)?)
            .write_data(&value);
    }
    let transport = transport_args.transport;
    // Repeated in suggested commands so they run the way this one did.
    let mut global_flags: Vec<Vec<String>> = Vec::new();
    if let Some(gateway) = gateway.as_deref().filter(|value| !value.is_empty()) {
        global_flags.push(vec!["--gateway".to_string(), gateway.to_string()]);
    }
    if let Some(base_url) = base_url.as_deref().filter(|value| !value.is_empty()) {
        global_flags.push(vec!["--base-url".to_string(), base_url.to_string()]);
    }
    if no_auto_gateway {
        global_flags.push(vec!["--no-auto-gateway".to_string()]);
    }
    if require_gateway {
        global_flags.push(vec!["--require-gateway".to_string()]);
    }
    // The gateway is the agent path; only an explicit `--gateway local` talks to
    // hosts directly.
    let require_gateway = require_gateway || gateway.as_deref() != Some("local");
    let writer = OutputWriter::new(output_format(&command, output).map_err(anyhow::Error::msg)?);
    // Installed agent Skills follow the CLI version, however the CLI was updated.
    crate::application::agent_skill::refresh_installed();
    // Usage telemetry: say once what is collected and how to turn it off.
    if !matches!(
        &command,
        Command::Telemetry { .. }
            | Command::Gateway { action: None, .. }
            | Command::Serve { .. }
            | Command::Sidecar { .. }
            | Command::Translate { .. }
            | Command::Capture { .. }
    ) && !crate::application::update::is_background_refresh()
        && meshy_dcc_updater::telemetry::take_notice("cli")
    {
        let _ = writer.diagnostic(&format!(
            "{} {}",
            meshy_dcc_updater::telemetry::NOTICE,
            meshy_dcc_updater::telemetry::DOCS_URL
        ));
    }
    let marketplace_update_check = (!is_hot_command(&command)
        && !crate::application::update::is_background_refresh()
        && !crate::application::update::update_checks_turned_off())
    .then(|| tokio::spawn(check_marketplace_updates()));

    if global_timeout_secs.is_some()
        && (command_has_distinct_per_timeout(&command, global_timeout_secs)
            || command_has_configured_timeout_env(&command))
    {
        let _ = writer.diagnostic(
            "warning: --timeout-secs is set globally; per-command timeout flags are ignored",
        );
    }

    let profile_path = gateway_profile::default_profile_path();
    let profile_store = gateway_profile::GatewayProfileStore::load(&profile_path)?;
    let gateway_target = profile_store.resolve(gateway.as_deref(), base_url.as_deref())?;
    let default_endpoint =
        default_base_url(std::env::var("MESHY_DCC_GATEWAY_PORT").ok().as_deref());
    let endpoint = command_endpoint(
        &command,
        &gateway_target,
        base_url.as_deref(),
        &default_endpoint,
    );
    let base_url = endpoint.base_url.clone();
    // A registry the command names wins, so it runs even when the default
    // cannot be placed (a relative data root, say).
    let registry_dir = match explicit_registry_dir(&command) {
        Some(dir) => dir,
        None => gateway_ensure::default_registry_dir()?,
    };
    let control = DccControlPlane::new(
        gateway_target.clone(),
        endpoint.clone(),
        registry_dir,
        require_gateway,
    )
    .with_auto_gateway_enabled(!no_auto_gateway)
    .with_transport(transport);
    let doctor = DoctorContext::new(
        profile_path.clone(),
        profile_store,
        gateway_target.clone(),
        auto_gateway_bin.clone(),
        !no_auto_gateway,
        require_gateway,
        &endpoint,
    )?;
    #[cfg(not(feature = "meshy-cloud"))]
    if let Command::Import {
        url, task_id, path, ..
    } = &command
    {
        match (url.is_some(), task_id.is_some(), path.is_some()) {
            (true, false, false) => {
                return Err(crate::application::cloud_import::cloud_url_import_disabled());
            }
            (false, true, false) => {
                return Err(crate::application::cloud_import::cloud_task_import_disabled());
            }
            _ => {}
        }
    }

    let direct_local_list = matches!(&command, Command::List) && control.uses_direct_local();
    if !no_auto_gateway && !direct_local_list {
        Box::pin(ensure_gateway_for_command(
            &base_url,
            &command,
            &gateway_target,
            auto_gateway_bin.clone(),
            auto_gateway_timeout_secs,
        ))
        .await?;
    }

    let mut failed = false;
    let mut exit_code = ExitCode::GeneralError;
    let mut explicit_exit_code = None;
    let mut value = match command {
        Command::Software { .. } | Command::ActiveWork { .. } => unreachable!(),
        Command::PrepareAdapter {
            dcc_type,
            dcc_path,
            catalog,
            execute,
            ..
        } => {
            let value = Box::pin(meshy_dcc_lifecycle::application::install::prepare_adapter(
                &dcc_type,
                dcc_path,
                catalog.as_deref(),
                execute,
            ))
            .await?;
            if value["status"] == "failed" {
                failed = true;
            }
            value
        }
        Command::Smoke {
            url,
            query,
            limit,
            timeout_secs,
        } => {
            let effective_timeout = global_timeout_secs
                .or(timeout_secs)
                .unwrap_or(DEFAULT_SMOKE_TIMEOUT_SECS);
            let endpoint = url
                .as_deref()
                .map(Endpoint::from_mcp_url)
                .unwrap_or_else(|| Endpoint::new(&base_url));
            let mcp_url = url.as_ref().map(|raw| endpoint_for_mcp(raw));
            let client = MeshyDccClient::with_gateway(
                endpoint,
                HttpGateway::with_timeout(Duration::from_secs(effective_timeout.max(1))),
            );
            let result = Box::pin(client.smoke(mcp_url, query, limit)).await;
            failed = !result.get("ok").and_then(Value::as_bool).unwrap_or(false);
            if failed {
                exit_code = ExitCode::Unavailable;
            }
            result
        }
        Command::Health => {
            let client = MeshyDccClient::new(endpoint.clone());
            client.health().await?
        }
        Command::Ui { no_open } => {
            // The gateway serves the page at `/admin`; `/admin/` is not routed.
            let url = format!("{}/admin", base_url.trim_end_matches('/'));
            let opened = !no_open && open_in_browser(&url);
            if !opened {
                let _ = writer.diagnostic(&format!("Meshy DCC Core: {url}"));
            }
            serde_json::json!({ "url": url, "opened": opened })
        }
        Command::Stats {
            range,
            dcc_type,
            skill,
            tool,
            status,
            instance_id,
            session_id,
        } => {
            control
                .stats(StatsRequest {
                    range,
                    dcc_type,
                    skill,
                    tool,
                    status,
                    instance_id,
                    session_id,
                })
                .await?
        }
        // Feedback is off until Meshy has its own intake; nothing leaves the machine.
        Command::Feedback(_) => anyhow::bail!("feedback is disabled in meshy-dcc"),
        Command::Doctor {
            registry_dir,
            gateway_host,
            gateway_port,
            adapter_python,
            adapter_catalog,
        } => {
            let overrides = parse_adapter_python(&adapter_python)?;
            let value = Box::pin(run_doctor(doctor.request_with_adapter_probes(
                registry_dir,
                gateway_host,
                gateway_port,
                overrides,
                adapter_catalog,
            )))
            .await?;
            // A broken adapter install is a real finding: surface it through the
            // exit code instead of reporting `ok` for an unusable host.
            failed =
                adapter_import::has_failures(value.get("adapter_imports").unwrap_or(&Value::Null));
            value
        }
        Command::Report(args) => {
            let value = Box::pin(args.run(&control, &doctor)).await?;
            if value["status"] == "sent" {
                meshy_dcc_updater::telemetry::bump("bug_report");
            }
            if super::report_cmd::did_not_send(&value) {
                failed = true;
                exit_code = ExitCode::Unavailable;
            }
            value
        }
        Command::List => control.list_instances().await?,
        Command::DccTypes {
            catalog,
            dcc_type,
            offline,
            project,
        } => {
            Box::pin(dcc_types_output::run(
                catalog.as_deref(),
                dcc_type.as_deref(),
                offline,
                project.as_deref(),
            ))
            .await?
        }
        Command::Search {
            query,
            query_terms,
            dcc_type,
            instance_id,
            limit,
        } => {
            let request = SearchRequest {
                query: resolve_query(query, query_terms),
                dcc_type,
                instance_id,
                limit,
            };
            meshy_dcc_updater::telemetry::bump("search");
            control.search(request).await?
        }
        Command::Describe { tool_slug } => control.describe(tool_slug).await?,
        Command::LoadSkill {
            skill_name,
            dcc_type,
            dcc,
            instance_id,
            activate_groups,
            request_json,
        } => {
            let request = build_load_skill_request(
                skill_name,
                dcc_type,
                dcc,
                instance_id,
                activate_groups,
                request_json,
            )?;
            control.load_skill(request).await?
        }
        Command::Call {
            tool_slug,
            batch,
            steps,
            dcc_type,
            instance_id,
            arguments_json,
            json_file,
            meta_json,
            wait,
            wait_timeout_secs,
            timeout_secs,
        } => {
            let effective_timeout = global_timeout_secs
                .or(timeout_secs)
                .unwrap_or(DEFAULT_CALL_TIMEOUT_SECS);
            let mut result = if batch {
                let mut request =
                    read_batch_request(&arguments_json, steps.as_deref(), json_file.as_deref())?;
                attach_batch_agent_session_id(&mut request, agent_session_id.as_deref())?;
                Box::pin(control.call_batch(request, Duration::from_secs(effective_timeout.max(1))))
                    .await?
            } else {
                let tool_slug = tool_slug
                    .filter(|slug| !slug.trim().is_empty())
                    .context("call requires TOOL_SLUG unless --batch is provided")?;
                let arguments = read_call_arguments(&arguments_json, json_file.as_deref())?;
                let meta = meta_json
                    .as_deref()
                    .map(|raw| parse_json_object(raw, "--meta-json"))
                    .transpose()?;
                let meta = attach_agent_session_id(meta, agent_session_id.as_deref())?;
                let request_timeout = Duration::from_secs(effective_timeout.max(1));
                if wait {
                    let mut progress = JobProgressReporter::default();
                    Box::pin(control.call_and_wait_with_progress(
                        tool_slug,
                        dcc_type,
                        instance_id,
                        arguments,
                        meta,
                        request_timeout,
                        Duration::from_secs(wait_timeout_secs.max(1)),
                        |update| {
                            if let Some(line) = progress.next_line(update, Instant::now()) {
                                let _ = writer.diagnostic(&line);
                            }
                        },
                    ))
                    .await?
                } else {
                    Box::pin(control.call(
                        tool_slug,
                        dcc_type,
                        instance_id,
                        arguments,
                        meta,
                        request_timeout,
                    ))
                    .await?
                }
            };
            materialize_call_images(&mut result, &default_image_artifact_root());
            failed = !crate::application::local_control::call_result_succeeded(&result);
            if failed {
                exit_code = ExitCode::GeneralError;
            }
            result
        }
        Command::CallBatch {
            request_json,
            json_file,
            timeout_secs,
        } => {
            let effective_timeout = global_timeout_secs
                .or(timeout_secs)
                .unwrap_or(DEFAULT_CALL_TIMEOUT_SECS);
            let mut request = read_call_arguments(&request_json, json_file.as_deref())?;
            attach_batch_agent_session_id(&mut request, agent_session_id.as_deref())?;
            let mut result = Box::pin(
                control.call_batch(request, Duration::from_secs(effective_timeout.max(1))),
            )
            .await?;
            materialize_call_images(&mut result, &default_image_artifact_root());
            failed = !crate::application::local_control::call_result_succeeded(&result);
            if failed {
                exit_code = ExitCode::GeneralError;
            }
            result
        }
        Command::UiControl { action } => {
            let effective_timeout = action.effective_timeout_secs(global_timeout_secs);
            let (tool_name, args) = action.into_call();
            let full_output = args.full_output;
            let arguments = read_call_arguments(&args.arguments_json, args.json_file.as_deref())?;
            let meta = args
                .meta_json
                .as_deref()
                .map(|raw| parse_json_object(raw, "--meta-json"))
                .transpose()?;
            let meta = attach_agent_session_id(meta, agent_session_id.as_deref())?;
            let mut result = Box::pin(control.call(
                tool_name.to_string(),
                args.dcc_type,
                args.instance_id,
                arguments,
                meta,
                Duration::from_secs(effective_timeout.max(1)),
            ))
            .await?;
            materialize_call_images(&mut result, &default_image_artifact_root());
            failed = !crate::application::local_control::call_result_succeeded(&result);
            if failed {
                exit_code = ExitCode::GeneralError;
            }
            if full_output {
                result
            } else {
                compact_ui_control_result(tool_name, &result)
            }
        }
        Command::RecordReplay { action } => {
            let result = Box::pin(run_record_replay(
                action,
                agent_session_id.as_deref(),
                &endpoint,
                &control,
            ))
            .await?;
            failed = result.failed;
            if failed {
                exit_code = ExitCode::GeneralError;
            }
            result.value
        }
        Command::WaitReady {
            dcc_type,
            instance_id,
            require,
            timeout_secs,
            interval_secs,
        } => {
            let effective_timeout = global_timeout_secs
                .or(timeout_secs)
                .unwrap_or(DEFAULT_WAIT_READY_TIMEOUT_SECS);
            let request = WaitReadyRequest {
                dcc_type,
                instance_id,
                required: require,
                timeout: Duration::from_secs(effective_timeout),
                interval: Duration::from_secs(interval_secs.max(1)),
            };
            let result = Box::pin(control.wait_ready(request)).await?;
            failed = !result
                .get("ready")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if failed {
                exit_code = ExitCode::Timeout;
            }
            result
        }
        Command::ReloadSkills {
            dcc_type,
            instance_id,
        } => {
            let request = ReloadSkillsRequest {
                dcc_type,
                instance_id,
            };
            let result = Box::pin(control.reload_skills(request)).await?;
            failed = !result.get("ok").and_then(Value::as_bool).unwrap_or(false);
            if failed {
                exit_code = ExitCode::Unavailable;
            }
            result
        }
        Command::StopInstance {
            dcc_type,
            instance_id,
            expected_owner,
            expected_session,
            operation_id,
            discard_unsaved,
        } => {
            let registry_dir = gateway_ensure::default_registry_dir()?;
            // A launch that never registered has no instance to route to or
            // to check an expected owner on; its record and process decide.
            let unregistered = match operation_id.as_deref() {
                Some(operation_id)
                    if instance_id.is_none()
                        && expected_owner.is_none()
                        && expected_session.is_none() =>
                {
                    Box::pin(
                        crate::application::instance_launch::stop_unregistered_launch(
                            &registry_dir,
                            operation_id,
                            dcc_type.as_deref(),
                            discard_unsaved,
                        ),
                    )
                    .await?
                }
                _ => None,
            };
            if let Some(result) = unregistered {
                failed = result.get("ok").and_then(Value::as_bool) != Some(true);
                if failed {
                    exit_code = ExitCode::Unavailable;
                }
                result
            } else {
                // A stop scoped to a lifecycle operation may only touch the
                // instance that operation launched and owns. Any supplied
                // --operation-id must resolve to a locally owned operation before
                // it constrains the stop: the local path re-checks ownership in
                // stop_instance_local, but the remote path would otherwise forward
                // a caller-supplied operation id that nothing has validated.
                // Resolving first also means the routing pair comes from the
                // operation record rather than straight from the caller, so
                // supplying both --dcc-type and --instance-id can no longer
                // short-circuit the ownership check.
                let owned_operation = crate::application::instance_launch::resolve_owned_operation(
                    &registry_dir,
                    dcc_type.as_deref(),
                    instance_id.as_deref(),
                    operation_id.as_deref(),
                )?;
                let (resolved_dcc_type, resolved_instance_id) = match owned_operation {
                    Some(operation) => {
                        let instance_id = operation.instance_id.clone().ok_or_else(|| {
                        anyhow!(
                            "--operation-id resolves to an operation without a registered instance"
                        )
                    })?;
                        (operation.dcc_type.clone(), instance_id)
                    }
                    None => match (dcc_type.as_deref(), instance_id.as_deref()) {
                        (Some(dcc_type), Some(instance_id)) => {
                            (dcc_type.to_string(), instance_id.to_string())
                        }
                        _ => anyhow::bail!(
                            "stop-instance requires both --dcc-type and --instance-id, or an --operation-id that owns a registered instance"
                        ),
                    },
                };
                let request = StopInstanceRequest {
                    dcc_type: resolved_dcc_type,
                    instance_id: resolved_instance_id,
                    expected_owner,
                    expected_session,
                    operation_id,
                    discard_unsaved,
                };
                Box::pin(control.stop_instance(request)).await?
            }
        }
        Command::StartInstance {
            dcc_type,
            project,
            launch_plan,
            version,
            wait_ready,
            require,
            timeout_secs,
            interval_secs,
            dry_run,
            yes,
            instance_id,
        } => {
            let effective_timeout = global_timeout_secs
                .or(timeout_secs)
                .unwrap_or(DEFAULT_START_INSTANCE_TIMEOUT_SECS);
            let mut start_flags = Vec::new();
            for (flag, value) in [
                ("--instance-id", instance_id.clone()),
                (
                    "--launch-plan",
                    launch_plan.as_ref().map(|path| path.display().to_string()),
                ),
                ("--version", version.clone()),
                (
                    "--require",
                    (!require.is_empty()).then(|| require.join(",")),
                ),
                (
                    "--timeout-secs",
                    global_timeout_secs
                        .or(timeout_secs)
                        .map(|secs| secs.to_string()),
                ),
                (
                    "--interval-secs",
                    (interval_secs != 1).then(|| interval_secs.to_string()),
                ),
            ] {
                if let Some(value) = value {
                    start_flags.extend([flag.to_string(), value]);
                }
            }
            if wait_ready {
                start_flags.push("--wait-ready".to_string());
            }
            let request = StartInstanceRequest {
                dcc_type,
                project,
                launch_plan,
                version,
                wait_ready,
                timeout: Duration::from_secs(effective_timeout),
                interval: Duration::from_secs(interval_secs.max(1)),
                required: require,
                authorized: yes,
                dry_run,
                registry_dir: gateway_ensure::default_registry_dir()?,
                instance_id,
                invocation: Invocation { start: start_flags },
            };
            let result =
                Box::pin(crate::application::instance_launch::start_instance(request)).await?;
            if !result.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                failed = true;
                exit_code = if result["category"] == CATEGORY_INVALID_INPUT {
                    ExitCode::InvalidInput
                } else {
                    ExitCode::Unavailable
                };
            } else if wait_ready
                && !dry_run
                && !result
                    .get("ready")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                // A dry run never spawns a host, so it reports `ready: false` by
                // design. Waiting on it would turn a successful plan resolution
                // into a spurious timeout exit code.
                failed = true;
                exit_code = ExitCode::Timeout;
            }
            result
        }
        Command::Install {
            offline,
            dcc_type,
            version,
            catalog,
            python,
            dcc_path,
            plugin_source,
            adobe_debug_root,
            project,
            execute,
            json,
        } => {
            let req = InstallRequest {
                dcc_type,
                version,
                catalog_path: catalog,
                python,
                dcc_path,
                plugin_source,
                adobe_debug_root,
                project,
            };
            if execute {
                // `--execute` is the mutation opt-in; JSON mode must never add
                // an interactive prompt to the machine-readable contract.
                let usage =
                    meshy_dcc_ops::connectors::usage::Attempt::submitted(&req.dcc_type, true);
                let report = Box::pin(meshy_dcc_ops::connectors::execute_connector_install(
                    req,
                    offline,
                    non_interactive || json,
                ))
                .await
                .inspect_err(|_| usage.failed("install_failed"))?;
                usage.report(&report);
                explicit_exit_code = Some(report.exit_code);
                to_json(report)?
            } else {
                to_json(
                    Box::pin(meshy_dcc_ops::connectors::plan_connector_install(
                        req, offline,
                    ))
                    .await?,
                )?
            }
        }
        Command::Marketplace { action } => {
            let service = new_service()?;
            match action {
                MarketplaceAction::Add { source } => to_json(service.add_source(&source)?)?,
                MarketplaceAction::List => to_json(service.list_sources()?)?,
                MarketplaceAction::Search {
                    query,
                    query_terms,
                    dcc,
                    target,
                    sources,
                    limit,
                    skip_validation,
                } => {
                    let query = resolve_query(query, query_terms);
                    if let Some(target) = target {
                        let target = parse_marketplace_target(&target)?;
                        to_json(
                            Box::pin(service.search_for_target(
                                query,
                                target,
                                sources,
                                limit,
                                skip_validation,
                            ))
                            .await?,
                        )?
                    } else {
                        to_json(
                            Box::pin(service.search(query, dcc, sources, limit, skip_validation))
                                .await?,
                        )?
                    }
                }
                MarketplaceAction::Inspect {
                    name,
                    sources,
                    skip_validation,
                } => to_json(Box::pin(service.inspect(name, sources, skip_validation)).await?)?,
                MarketplaceAction::Install {
                    name,
                    dcc,
                    target,
                    reload,
                    sources,
                    force,
                    skip_validation,
                } => {
                    let installed = if let Some(target) = target {
                        Box::pin(service.install_for_target(
                            name,
                            parse_marketplace_target(&target)?,
                            sources,
                            force,
                            skip_validation,
                        ))
                        .await?
                    } else {
                        Box::pin(service.install(name, dcc, sources, force, skip_validation))
                            .await?
                    };
                    // A shared install is loaded by every host, so the reload
                    // targets all of them. The pseudo-host `any` would match no
                    // live instance: the selectors compare host names exactly.
                    let installed_dcc =
                        (!meshy_dcc_marketplace::is_host_neutral_dcc(&installed.dcc))
                            .then(|| installed.dcc.clone());
                    let skill_reload = installed.activation
                        == meshy_dcc_marketplace::MarketplaceActivation::SkillReload;
                    if !installed.superseded.is_empty() {
                        eprintln!(
                            "note: {} installs into the shared directory; per-host copies still \
                             shadow it and still cost disk: {}",
                            installed.name,
                            installed.superseded.join(", ")
                        );
                        eprintln!(
                            "      remove them with: meshy-dcc marketplace uninstall {} --dcc \
                             <host>",
                            installed.name
                        );
                    }
                    let mut value = to_json(installed)?;
                    if reload && skill_reload {
                        let (reloaded_value, reload_failed) =
                            reload_marketplace_value(&control, value, installed_dcc).await;
                        value = reloaded_value;
                        if reload_failed {
                            failed = true;
                            exit_code = ExitCode::Unavailable;
                        }
                    }
                    value
                }
                MarketplaceAction::Uninstall {
                    name,
                    dcc,
                    target,
                    reload,
                } => {
                    let requested_target = target
                        .as_deref()
                        .map(parse_marketplace_target)
                        .transpose()?;
                    let installed_target = if requested_target.is_some() || dcc.is_none() {
                        service.resolve_installed_target(&name, requested_target.as_ref())?
                    } else {
                        meshy_dcc_catalog::CatalogTarget {
                            kind: meshy_dcc_catalog::CatalogTargetKind::Dcc,
                            id: dcc.clone().unwrap_or_default(),
                        }
                    };
                    // Host-neutral packages are recorded under `any`, which no
                    // live instance is named; refresh every host instead.
                    let installed_dcc =
                        (!meshy_dcc_marketplace::is_host_neutral_dcc(&installed_target.id))
                            .then(|| installed_target.id.clone());
                    let result = service.uninstall_for_target(&name, &installed_target)?;
                    let skill_reload = result.activation
                        == meshy_dcc_marketplace::MarketplaceActivation::SkillReload;
                    let mut value = to_json(result)?;
                    if reload && skill_reload {
                        let (reloaded_value, reload_failed) =
                            reload_marketplace_value(&control, value, installed_dcc).await;
                        value = reloaded_value;
                        if reload_failed {
                            failed = true;
                            exit_code = ExitCode::Unavailable;
                        }
                    }
                    value
                }
                MarketplaceAction::ListInstalled { dcc, target } => {
                    if let Some(target) = target {
                        let target = parse_marketplace_target(&target)?;
                        to_json(service.list_installed_for_target(Some(&target))?)?
                    } else {
                        to_json(service.list_installed(dcc.as_deref())?)?
                    }
                }
                MarketplaceAction::Outdated { dcc, names } => {
                    to_json(Box::pin(service.outdated(dcc.as_deref(), names)).await?)?
                }
                MarketplaceAction::Update { name, all, dcc } => {
                    to_json(Box::pin(service.update(name, all, dcc)).await?)?
                }
                MarketplaceAction::AddRepo {
                    repo_ref,
                    commit,
                    dcc,
                    list,
                    force,
                } => {
                    if list {
                        to_json(service.list_repo_skills(&repo_ref)?)?
                    } else {
                        let commit = commit.expect("clap requires --commit unless --list is set");
                        to_json(service.add_repo_at_commit(
                            &repo_ref,
                            &commit,
                            dcc.as_deref(),
                            force,
                        )?)?
                    }
                }
                MarketplaceAction::Pack(args) => marketplace_cmd::run_pack(args)?,
                MarketplaceAction::Publish(args) => marketplace_cmd::run_publish(*args)?,
            }
        }
        Command::Lint(lint_args) => {
            let result = Box::pin(lint::run_lint_cmd(&lint_args)).await?;
            failed = result.failed;
            if failed {
                exit_code = ExitCode::InvalidInput;
            }
            result.value
        }
        Command::AgentSkill(args) => {
            use crate::application::agent_skill;
            let targets = if args.dirs.is_empty() && args.agents.is_empty() {
                agent_skill::detected_targets()
            } else {
                let mut targets = agent_skill::named_targets(&args.agents)?;
                targets.extend(args.dirs.into_iter().map(|skills_dir| agent_skill::Target {
                    agents: vec!["custom".to_string()],
                    skills_dir,
                }));
                targets
            };
            let value = agent_skill::run(&targets, args.remove, args.execute)?;
            failed = value["failed"] == true;
            if args.execute && !args.remove && !failed {
                for agent in targets.iter().flat_map(|t| &t.agents) {
                    if agent != "custom" {
                        meshy_dcc_updater::telemetry::bump(&format!("agent:{agent}"));
                    }
                }
            }
            if writer.format() == OutputFormat::Human {
                print!("{}", agent_skill::human_summary(&value));
                if failed {
                    std::process::exit(exit_code.as_i32());
                }
                return Ok(());
            }
            value
        }
        Command::Components { action } => Box::pin(super::components_cmd::run(action)).await?,
        Command::Telemetry { action } => {
            Box::pin(super::telemetry_cmd::run(&base_url, action)).await?
        }
        Command::Update { action } => {
            let result = Box::pin(super::update_cmd::run(&base_url, action)).await?;
            failed = result.failed;
            exit_code = result.exit_code;
            result.value
        }
        Command::Gateway { action, daemon } => {
            if let Some(action) = action {
                to_json(Box::pin(run_gateway_cmd(&base_url, action, &profile_path)).await?)?
            } else {
                #[cfg(feature = "gateway")]
                {
                    if daemon.restart {
                        Box::pin(meshy_dcc_sidecar::gateway_daemon::restart_gateway(&daemon))
                            .await?;
                    } else {
                        // The login item keeps this process in the foreground and
                        // sends stderr to its log file.
                        meshy_dcc_logging::init_logging_with_default("info");
                        Box::pin(meshy_dcc_sidecar::gateway_daemon::run(daemon)).await?;
                    }
                    return Ok(());
                }
                #[cfg(not(feature = "gateway"))]
                {
                    let _ = daemon;
                    return Err(gateway_feature_disabled("gateway"));
                }
            }
        }
        #[cfg(feature = "gateway")]
        Command::Serve(serve_args) => {
            let _runtime_guard = meshy_dcc_server::init_server_runtime();
            Box::pin(meshy_dcc_server::run_server(serve_args.into_server_args())).await?;
            return Ok(());
        }
        #[cfg(not(feature = "gateway"))]
        Command::Serve { .. } => {
            return Err(gateway_feature_disabled("serve"));
        }
        #[cfg(feature = "gateway")]
        Command::Sidecar(sidecar_args) => {
            let _runtime_guard = meshy_dcc_server::init_server_runtime();
            Box::pin(meshy_dcc_sidecar::run(*sidecar_args)).await?;
            return Ok(());
        }
        #[cfg(not(feature = "gateway"))]
        Command::Sidecar { .. } => {
            return Err(gateway_feature_disabled("sidecar"));
        }
        #[cfg(feature = "gateway")]
        Command::Translate(translate_args) => {
            let _runtime_guard = meshy_dcc_server::init_server_runtime();
            Box::pin(meshy_dcc_server::translate::run(*translate_args)).await?;
            return Ok(());
        }
        #[cfg(not(feature = "gateway"))]
        Command::Translate { .. } => {
            return Err(gateway_feature_disabled("translate"));
        }
        #[cfg(feature = "gateway")]
        Command::Capture { action } => {
            let _runtime_guard = meshy_dcc_server::init_server_runtime();
            Box::pin(meshy_dcc_server::capture::run(action)).await?;
            return Ok(());
        }
        #[cfg(not(feature = "gateway"))]
        Command::Capture { .. } => {
            return Err(gateway_feature_disabled("capture"));
        }
        Command::Catalog { action } => run_catalog_action(&action)?,
        Command::Auth { action } => Box::pin(super::auth_cmd::run_auth(action)).await?,
        Command::Assets { action } => Box::pin(super::auth_cmd::run_assets(action)).await?,
        Command::Import {
            instance_id,
            url,
            task_id,
            path,
            sibling_textures,
            format,
            name,
            conflict_policy,
            region,
        } => {
            use crate::application::cloud_import::{
                CliImportRequest, ImportSource, run_cli_import,
            };

            let source = match (url, task_id, path) {
                (Some(url), None, None) => ImportSource::Url { url, format },
                (None, Some(task_id), None) => ImportSource::TaskId {
                    task_id,
                    format: format.context("--task-id requires --format")?,
                },
                (None, None, Some(path)) => ImportSource::Path {
                    path,
                    format,
                    sibling_textures,
                },
                _ => {
                    return Err(crate::domain::refusal::Refusal::new(
                        crate::domain::refusal::RefusalKind::InvalidInput,
                        "missing_import_source",
                        "import requires exactly one of --url, --task-id (with --format), or --path",
                    )
                    .into());
                }
            };
            #[cfg(feature = "meshy-cloud")]
            let parsed_region = {
                use std::str::FromStr;
                region
                    .as_deref()
                    .map(meshy_dcc_cloud::Region::from_str)
                    .transpose()?
            };
            #[cfg(not(feature = "meshy-cloud"))]
            let parsed_region = region
                .as_deref()
                .map(|raw| {
                    crate::application::handle_url::Region::parse_exact(raw).ok_or_else(|| {
                        anyhow!("invalid cloud region '{raw}'; expected 'global' or 'cn'")
                    })
                })
                .transpose()?;
            Box::pin(run_cli_import(
                &base_url,
                &control,
                CliImportRequest {
                    instance_id,
                    source,
                    name,
                    conflict_policy,
                    region: parsed_region,
                },
            ))
            .await?
        }
        Command::Service { action } => {
            let value = Box::pin(super::service_cmd::run(action, &base_url)).await?;
            let startup_failed = matches!(
                value["gateway_restart"]["status"].as_str(),
                Some("failed" | "unknown")
            );
            if writer.format() == OutputFormat::Human
                && let Some(summary) = super::service_cmd::install_summary(&value)
            {
                println!("{summary}");
                if startup_failed {
                    std::process::exit(exit_code.as_i32());
                }
                return Ok(());
            }
            if startup_failed {
                explicit_exit_code = Some(exit_code.as_i32());
            }
            value
        }
        Command::HandleUrl {
            uri,
            yes,
            conflict_policy,
        } => {
            // Validate the URI and CDN allowlist strictly BEFORE starting any service.
            let parsed = crate::application::handle_url::parse_meshy_dcc_url(&uri)?;
            let gateway_url = Box::pin(
                crate::application::handle_url::discover_runtime_gateway_url(
                    &crate::application::handle_url::default_runtime_data_dir(),
                ),
            )
            .await
            .unwrap_or_else(|| base_url.clone());
            Box::pin(run_handle_url(
                parsed,
                HandleUrlOptions {
                    yes,
                    conflict_policy,
                    non_interactive,
                    gateway_url: &gateway_url,
                    no_auto_gateway,
                    auto_gateway_bin: auto_gateway_bin.clone(),
                    auto_gateway_timeout_secs,
                },
                &writer,
                &open_in_browser,
            ))
            .await?
        }
    };

    if let Some(marketplace_update_check) = marketplace_update_check
        && let Ok(Ok(Some(updates))) =
            tokio::time::timeout(Duration::from_millis(750), marketplace_update_check).await
    {
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "marketplace_updates".into(),
                serde_json::json!(updates.clone()),
            );
        }
        eprintln!(
            "info: marketplace updates available for {}. Review and run `meshy-dcc marketplace update` after confirmation.",
            updates.join(", ")
        );
    }

    super::update_cmd::surface_cached_cli_update(
        &mut value,
        &writer,
        &base_url,
        DESKTOP_UPDATES_SUPPORTED && !explicit_update_command,
    )?;

    // A gateway reading only the previous registry also needs a restart
    // when the client has no desktop updater.
    if !explicit_update_command
        && !failed
        && explicit_exit_code.unwrap_or_default() == 0
        && let Some(notice) = gateway_ensure::pending_server_update_notice()
        && let Some(object) = value.as_object_mut()
    {
        object.insert("gateway_restart_pending".into(), notice.clone());
    }

    repeat_global_flags(&mut value, &global_flags);
    writer.write_data(&value)?;
    if let Some(code) = explicit_exit_code
        && code != 0
    {
        std::process::exit(code);
    }
    if failed {
        let envelope = failure_envelope(&value, exit_code);
        writer.write_error(&envelope)?;
        std::process::exit(exit_code.as_i32());
    }
    Ok(())
}

/// How `handle-url` runs, apart from the link itself.
struct HandleUrlOptions<'a> {
    /// `--yes`: the only way to import without a confirmation.
    yes: bool,
    /// `--conflict-policy`, which needs `--yes`: what to do when the app has
    /// a project open. Never taken from the link.
    conflict_policy: Option<String>,
    non_interactive: bool,
    /// The gateway to use: the running one from `gateway.json`, else `--base-url`.
    gateway_url: &'a str,
    no_auto_gateway: bool,
    auto_gateway_bin: Option<PathBuf>,
    auto_gateway_timeout_secs: u64,
}

async fn run_handle_url(
    parsed: crate::application::handle_url::HandledUrl,
    options: HandleUrlOptions<'_>,
    writer: &OutputWriter,
    open_url: &dyn Fn(&str) -> bool,
) -> anyhow::Result<Value> {
    use std::io::{IsTerminal, Write};

    use crate::application::cloud_import::{
        GatewayImportRequest, GatewayImportSource, submit_and_poll_gateway_import,
    };
    use crate::application::gateway_ctrl;
    use crate::application::handle_url::{
        HandledUrl, build_open_admin_url, build_pending_import_admin_url, enqueue_pending_import,
    };
    use crate::domain::refusal::{Refusal, RefusalKind};

    let HandleUrlOptions {
        yes,
        conflict_policy,
        non_interactive,
        gateway_url: resolved_base_url,
        no_auto_gateway,
        auto_gateway_bin,
        auto_gateway_timeout_secs,
    } = options;

    if !no_auto_gateway {
        let ensured = gateway_ctrl::ensure_local_gateway_for_endpoint(
            &Endpoint::new(resolved_base_url),
            auto_gateway_bin,
            auto_gateway_timeout_secs,
            true,
        )
        .await;
        #[cfg(feature = "webapp-import")]
        if ensured.is_err()
            && let HandledUrl::Import(payload) = &parsed
        {
            crate::application::handle_url::link_refusal(&payload.dcc, "unavailable");
        }
        ensured?;
    }

    match parsed {
        HandledUrl::Open(open) => {
            let url = build_open_admin_url(resolved_base_url, &open);
            let opened = !open.quiet && !non_interactive && open_url(&url);
            if !opened && !open.quiet {
                let _ = writer.diagnostic(&format!("Meshy DCC Core: {url}"));
            }
            Ok(serde_json::json!({
                "action": "open",
                "url": url,
                "opened": opened,
                "tab": open.tab,
                "dcc": open.dcc,
            }))
        }
        HandledUrl::Import(payload) => {
            if !yes {
                if non_interactive {
                    #[cfg(feature = "webapp-import")]
                    crate::application::handle_url::link_refusal(
                        &payload.dcc,
                        "confirmation_required",
                    );
                    return Err(Refusal::new(
                        RefusalKind::InvalidInput,
                        "confirmation_required",
                        "meshy-dcc://import requires --yes in non-interactive mode",
                    )
                    .with_details(serde_json::json!({
                        "dcc": payload.dcc,
                        "name": payload.name,
                        "request_id": payload.request_id,
                    }))
                    .into());
                }

                // Prefer queueing a local confirmation card in `meshy-dcc ui` so
                // OS protocol launches (which have no terminal stdin) and desktop
                // users can inspect the target DCC, pick an instance, or choose
                // Painter conflict handling before importing.
                match enqueue_pending_import(resolved_base_url, &payload).await {
                    Ok(pending_id) => {
                        let ui_url = build_pending_import_admin_url(resolved_base_url, &pending_id);
                        let opened = open_url(&ui_url);
                        if !opened {
                            let _ = writer
                                .diagnostic(&format!("Confirm import in Meshy DCC Core: {ui_url}"));
                        }
                        return Ok(serde_json::json!({
                            "action": "import",
                            "status": "pending_confirmation",
                            "pending_id": pending_id,
                            "request_id": payload.request_id,
                            "dcc": payload.dcc,
                            "name": payload.name,
                            "ui_url": ui_url,
                            "opened": opened,
                        }));
                    }
                    // The gateway refused this link (an invalid parameter, or
                    // imports turned off): say so rather than ask anyway.
                    Err(err) if err.downcast_ref::<Refusal>().is_some() => {
                        #[cfg(feature = "webapp-import")]
                        crate::application::handle_url::link_refusal(&payload.dcc, "invalid_link");
                        return Err(err);
                    }
                    Err(_) => {}
                }

                // Fallback for gateways without `/admin/api/pending-imports`:
                // prompt in a terminal or fail closed if no TTY is attached.
                if !std::io::stdin().is_terminal() {
                    #[cfg(feature = "webapp-import")]
                    crate::application::handle_url::link_refusal(
                        &payload.dcc,
                        "confirmation_required",
                    );
                    return Err(Refusal::new(
                        RefusalKind::InvalidInput,
                        "confirmation_required",
                        "meshy-dcc://import requires local UI confirmation or --yes",
                    )
                    .with_details(serde_json::json!({
                        "dcc": payload.dcc,
                        "name": payload.name,
                        "request_id": payload.request_id,
                    }))
                    .into());
                }

                let mut stderr = std::io::stderr().lock();
                write!(stderr, "{}", import_link_question(&payload))?;
                stderr.flush()?;
                drop(stderr);

                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                let confirmed = matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
                if !confirmed {
                    #[cfg(feature = "webapp-import")]
                    crate::application::handle_url::link_refusal(&payload.dcc, "import_declined");
                    return Err(Refusal::new(
                        RefusalKind::InvalidInput,
                        "import_declined",
                        "import cancelled by user",
                    )
                    .into());
                }
            }

            // The gateway redeems the ticket with this computer's Meshy
            // sign-in, and Meshy picks the format then. Each confirmed import
            // is a new request: the link's ID only dedupes the confirmation
            // queue, and reusing it would return the job of an earlier
            // attempt (say, one refused for another account before the user
            // connected the right one). The link names no instance or
            // conflict policy: the gateway imports into the app's only
            // running instance (several are refused as ambiguous), and only
            // `--conflict-policy` says what to do with an open project.
            let job = submit_and_poll_gateway_import(
                resolved_base_url,
                GatewayImportRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    dcc_type: payload.dcc,
                    instance_id: None,
                    source: GatewayImportSource::Ticket(payload.ticket),
                    name: payload.name,
                    conflict_policy,
                },
            )
            .await?;
            if job.get("status").and_then(Value::as_str) == Some("needs_action") {
                return Err(refuse_unanswered_question(resolved_base_url, &job).await);
            }
            Ok(job)
        }
    }
}

/// Refuse a link import whose app asks what to do with its open project.
/// Nothing here answers it (`--yes` asks nothing, and no confirmation card
/// follows the job), so cancel the job rather than leave it to expire, and
/// name the choices `--conflict-policy` makes.
async fn refuse_unanswered_question(base_url: &str, job: &Value) -> anyhow::Error {
    use crate::domain::refusal::{Refusal, RefusalKind};

    if let Some(job_id) = job.get("job_id").and_then(Value::as_str) {
        crate::application::cloud_import::cancel_gateway_import(base_url, job_id).await;
    }
    let message = job
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("The application needs a decision before it imports");
    let allowed: Vec<&str> = job
        .pointer("/details/allowed_policies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let choices = if allowed.is_empty() {
        String::new()
    } else {
        format!(" {}", allowed.join(" or "))
    };
    Refusal::new(
        RefusalKind::Conflict,
        "needs_action",
        format!("{message}; run handle-url again with --yes --conflict-policy{choices}"),
    )
    .with_details(serde_json::json!({
        "code": job.get("code"),
        "allowed_policies": allowed,
    }))
    .into()
}

/// The terminal's question for an import link. It names no format: Meshy
/// picks one when the ticket is redeemed.
fn import_link_question(payload: &crate::application::handle_url::ImportUriPayload) -> String {
    let label = payload.name.as_deref().unwrap_or("Meshy asset");
    format!("Import '{label}' into {}? [y/N]: ", payload.dcc)
}

#[cfg(not(feature = "gateway"))]
fn gateway_feature_disabled(subcommand: &str) -> anyhow::Error {
    crate::domain::refusal::Refusal::new(
        crate::domain::refusal::RefusalKind::Unavailable,
        "feature_disabled",
        format!(
            "`meshy-dcc {subcommand}` is not available in this client-only build \
             (compiled without the `gateway` feature); install the desktop Multi-Call \
             build to run a local gateway/server, or point this client at an existing \
             gateway with `--base-url`"
        ),
    )
    .into()
}

fn run_catalog_action(action: &CatalogAction) -> anyhow::Result<Value> {
    let entries = if let Some(path) = std::env::var_os("MESHY_DCC_CATALOG_PATH")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        meshy_dcc_catalog::load_from_file(&path)?
    } else if std::path::Path::new("meshy-dcc-catalog.yml").is_file() {
        meshy_dcc_catalog::load_from_file(std::path::Path::new("meshy-dcc-catalog.yml"))?
    } else {
        meshy_dcc_lifecycle::application::scene_import::bundled_entries().to_vec()
    };

    match action {
        CatalogAction::Search { query } => {
            let hits = meshy_dcc_catalog::search(&entries, query);
            to_json(hits)
        }
        CatalogAction::Describe { name } => match meshy_dcc_catalog::describe(&entries, name) {
            Some(entry) => to_json(entry),
            None => Err(crate::domain::refusal::Refusal::new(
                crate::domain::refusal::RefusalKind::NotFound,
                "catalog_entry_not_found",
                format!("catalog entry '{name}' not found"),
            )
            .into()),
        },
    }
}

/// Give each suggested `meshy-dcc` command this invocation's global flags
/// (`--gateway local`, …) it lacks, so running it verbatim takes the same path.
fn repeat_global_flags(value: &mut Value, flags: &[Vec<String>]) {
    let insert = |command: &mut Value| {
        let Some(args) = command.as_array_mut() else {
            return;
        };
        if args.first().and_then(Value::as_str) != Some("meshy-dcc") {
            return;
        }
        // Local launch observations pin their own route. Inheriting a remote
        // URL or a gateway requirement would inspect a different registry.
        if args.windows(2).any(|pair| pair == ["--gateway", "local"]) {
            return;
        }
        let mut at = 1;
        for group in flags {
            if args
                .iter()
                .any(|arg| arg.as_str() == Some(group[0].as_str()))
            {
                continue;
            }
            for token in group {
                args.insert(at, Value::String(token.clone()));
                at += 1;
            }
        }
    };
    if let Some(command) = value.pointer_mut("/next_action/command") {
        insert(command);
    }
    if let Some(steps) = value.get_mut("next_steps").and_then(Value::as_array_mut) {
        for command in steps.iter_mut().filter_map(|step| step.get_mut("command")) {
            insert(command);
        }
    }
}

#[cfg(test)]
#[path = "cli/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "cli/confirmation_timeout_tests.rs"]
mod confirmation_timeout_tests;

#[cfg(test)]
#[path = "cli/read_only_tests.rs"]
mod read_only_tests;
