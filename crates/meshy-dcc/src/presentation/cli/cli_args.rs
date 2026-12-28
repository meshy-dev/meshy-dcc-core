//! CLI surface declaration and argument parsing for `meshy-dcc`.
//!
//! This module owns the clap command tree and the pure helpers that turn raw
//! flag values into domain requests. Command execution stays in `cli`.

use std::io::Read;
use std::path::PathBuf;

use anyhow::{Context, anyhow};
use clap::Subcommand;
use meshy_dcc_gateway_ensure::idle_timeout;
use serde_json::{Map, Value};

#[cfg(feature = "gateway")]
pub(crate) type GatewayDaemonCliArgs = meshy_dcc_sidecar::gateway_daemon::GatewayArgs;

#[cfg(not(feature = "gateway"))]
#[derive(Debug, Default, clap::Args)]
pub(crate) struct GatewayDaemonCliArgs {
    #[arg(long, env = "MESHY_DCC_REGISTRY_DIR")]
    pub(crate) registry_dir: Option<PathBuf>,
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
    pub(crate) _extra: Vec<String>,
}

/// Catalog subcommand: query the public Meshy DCC catalog.
#[derive(Debug, Subcommand)]
pub(crate) enum CatalogAction {
    /// Search the catalog by keyword (name, description, DCC type, tags).
    Search {
        /// Keyword to search for. Omit to list all entries.
        #[arg(long, default_value = "")]
        query: String,
    },
    /// Show full details for a single catalog entry by exact name.
    Describe {
        /// Exact catalog entry name (e.g. meshy-dcc-maya-skills).
        #[arg(long)]
        name: String,
    },
}

use crate::domain::rest::LoadSkillRequest;

use super::record_replay::RecordReplayAction;
use crate::presentation::feedback_cmd::FeedbackArgs;
use crate::presentation::marketplace_cmd::MarketplaceAction;
use crate::presentation::output::OutputFormat;
use crate::presentation::report_cmd::ReportArgs;

pub(crate) fn parse_output_format(s: &str) -> Result<OutputFormat, String> {
    OutputFormat::from_flag(s)
}

// clap keeps flattened command arguments by value; this parser enum is short-lived.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Observe catalog-backed local software paths and adapter preparation, without projects.
    Software {
        #[arg(long, env = "MESHY_DCC_CATALOG_PATH")]
        catalog: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Verify and prepare an adapter without modifying any project.
    PrepareAdapter {
        #[arg(long)]
        dcc_type: String,
        #[arg(long)]
        dcc_path: Option<PathBuf>,
        #[arg(long, env = "MESHY_DCC_CATALOG_PATH")]
        catalog: Option<PathBuf>,
        #[arg(long)]
        execute: bool,
        #[arg(long)]
        json: bool,
    },
    /// Read Core lifecycle, in-flight call and pending/running job evidence. Never starts services.
    ActiveWork {
        #[arg(long)]
        agent_name: Option<String>,
        #[arg(long)]
        session_id: Option<String>,
        #[arg(long)]
        turn_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Run health + MCP + REST smoke checks against a service.
    Smoke {
        /// MCP URL or base URL. Accepts either http://host:port or http://host:port/mcp.
        #[arg(long)]
        url: Option<String>,
        /// Query used for the REST dynamic-capability search check.
        #[arg(long, default_value = "sphere")]
        query: String,
        /// Result limit used for the REST dynamic-capability search check.
        #[arg(long, default_value = "5")]
        limit: usize,
        /// Per-request timeout for smoke checks.
        #[arg(long)]
        timeout_secs: Option<u64>,
    },
    /// Check the configured gateway or per-DCC REST endpoint.
    Health,
    /// Open the Meshy DCC Core window in the browser, starting the local gateway first.
    Ui {
        /// Print the address without opening a browser.
        #[arg(long)]
        no_open: bool,
    },
    /// Query persisted gateway tool-call statistics with composable filters.
    Stats {
        /// Time window: 1h, 24h, 7d, or all.
        #[arg(long, default_value = "all", value_parser = ["1h", "24h", "7d", "all"])]
        range: String,
        #[arg(long)]
        dcc_type: Option<String>,
        #[arg(long)]
        skill: Option<String>,
        #[arg(long)]
        tool: Option<String>,
        #[arg(long, value_parser = ["success", "failure"])]
        status: Option<String>,
        #[arg(long)]
        instance_id: Option<String>,
        #[arg(long)]
        session_id: Option<String>,
    },
    /// File structured feedback at the gateway, including after a DCC instance exits.
    #[command(hide = true)]
    Feedback(FeedbackArgs),
    /// Report local defaults and startup diagnostics without launching services.
    Doctor {
        /// FileRegistry directory to inspect. Defaults to core's shared registry path.
        #[arg(long)]
        registry_dir: Option<PathBuf>,
        /// Gateway host to probe without starting it. Defaults to the gateway the
        /// other commands use.
        #[arg(long)]
        gateway_host: Option<String>,
        /// Gateway port to probe without starting it. Defaults to the gateway the
        /// other commands use (`--base-url`, `MESHY_DCC_GATEWAY_PORT`, else 19765).
        #[arg(long)]
        gateway_port: Option<u16>,
        /// Probe one adapter's importability in a specific interpreter.
        ///
        /// Repeatable, `<dcc_type>=<python>`, e.g. `maya=/usr/autodesk/maya2026/bin/mayapy`.
        /// Required to grade adapters when MESHY_DCC_PYTHON_EXECUTABLE is unset: doctor
        /// never guesses an ambient interpreter, because that reports false
        /// "missing" rows for adapters installed into a host's own interpreter.
        #[arg(long = "adapter-python", value_name = "DCC=PYTHON")]
        adapter_python: Vec<String>,
        /// Read a custom adapter catalog when resolving adapter package names.
        #[arg(long, value_name = "PATH")]
        adapter_catalog: Option<PathBuf>,
    },
    /// Send Meshy a bug report. Shows the exact payload; nothing is sent without --yes.
    Report(ReportArgs),
    /// List live DCC instances from the local registry or selected gateway profile.
    List,
    /// List adapter-backed DCC types from the release catalog.
    DccTypes {
        /// Use a still-valid signed cache or the bundled catalog without checking online.
        #[arg(
            long,
            env = "MESHY_DCC_INSTALL_OFFLINE",
            value_parser = clap::builder::BoolishValueParser::new()
        )]
        offline: bool,
        /// Read a custom adapter catalog instead of the release catalog.
        #[arg(long, env = "MESHY_DCC_CATALOG_PATH")]
        catalog: Option<PathBuf>,
        /// Resolve one DCC's catalog and live-instance states independently.
        #[arg(long)]
        dcc_type: Option<String>,
        /// Absolute project root. Lets a zero-instance decision recommend
        /// `start-instance` when the adapter published a launch plan.
        #[arg(long, value_name = "PATH")]
        project: Option<PathBuf>,
    },
    /// Search callable tools, or list the complete loaded inventory when no query is provided.
    Search {
        /// Query text. Positional words are also accepted, for example `search create sphere`.
        #[arg(short, long, conflicts_with = "query_terms")]
        query: Option<String>,
        /// Unquoted positional query words joined with spaces.
        #[arg(value_name = "QUERY", num_args = 1.., conflicts_with = "query")]
        query_terms: Vec<String>,
        #[arg(long)]
        dcc_type: Option<String>,
        /// Filter to a full instance UUID or unique >=4-character prefix.
        #[arg(long)]
        instance_id: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Describe one tool slug.
    Describe { tool_slug: String },
    /// Load a skill on a local or gateway-managed DCC instance.
    LoadSkill {
        #[arg(value_name = "SKILL_NAME")]
        skill_name: Option<String>,
        #[arg(long)]
        dcc_type: Option<String>,
        #[arg(long)]
        dcc: Option<String>,
        #[arg(long)]
        instance_id: Option<String>,
        #[arg(long, value_name = "BOOL")]
        activate_groups: Option<bool>,
        #[arg(long = "json")]
        request_json: Option<String>,
    },
    /// Invoke one tool slug, or an ordered batch with --batch.
    Call {
        #[arg(value_name = "TOOL_SLUG", required_unless_present = "batch")]
        tool_slug: Option<String>,
        /// Invoke an ordered gateway batch instead of one tool.
        #[arg(
            long,
            conflicts_with_all = ["tool_slug", "dcc_type", "instance_id", "meta_json", "wait"]
        )]
        batch: bool,
        /// JSON array of batch call steps. Requires --batch.
        #[arg(long, value_name = "JSON", requires = "batch", conflicts_with_all = ["arguments_json", "json_file"])]
        steps: Option<String>,
        /// DCC type for direct backend-tool calls without a dotted gateway slug.
        #[arg(long)]
        dcc_type: Option<String>,
        /// Full instance UUID or unique >=4-character prefix for direct calls.
        #[arg(long)]
        instance_id: Option<String>,
        #[arg(long = "json", default_value = "{}")]
        arguments_json: String,
        /// Read call arguments from a UTF-8 JSON file, or '-' for stdin.
        #[arg(long, value_name = "PATH", conflicts_with = "arguments_json")]
        json_file: Option<PathBuf>,
        #[arg(long)]
        meta_json: Option<String>,
        /// Poll an asynchronous job through the same DCC route until it reaches a terminal state.
        #[arg(long, conflicts_with = "batch")]
        wait: bool,
        /// Maximum total time to wait for an asynchronous job.
        #[arg(
            long,
            default_value = "600",
            requires = "wait",
            conflicts_with = "batch"
        )]
        wait_timeout_secs: u64,
        /// Per-request timeout for the tool call. Increase for renders and other long-running sync tools.
        #[arg(long, env = "MESHY_DCC_CLI_CALL_TIMEOUT_SECS")]
        timeout_secs: Option<u64>,
    },
    /// Compatibility alias for `call --batch`.
    #[command(hide = true)]
    CallBatch {
        /// JSON object containing `calls` and optional `stop_on_error`.
        #[arg(long = "json", default_value = "{\"calls\":[]}")]
        request_json: String,
        /// Read the batch request from a UTF-8 JSON file, or '-' for stdin.
        #[arg(long, value_name = "PATH", conflicts_with = "request_json")]
        json_file: Option<PathBuf>,
        #[arg(long, env = "MESHY_DCC_CLI_CALL_TIMEOUT_SECS")]
        timeout_secs: Option<u64>,
    },
    /// Run the scoped DCC UI Control fallback through stable ui-control tools.
    UiControl {
        #[command(subcommand)]
        action: UiControlAction,
    },
    /// Record, review, compile, and explicitly replay a demonstrated workflow.
    RecordReplay {
        #[command(subcommand)]
        action: RecordReplayAction,
    },
    /// Wait until a local or gateway-managed instance reports readiness bits.
    WaitReady {
        #[arg(long)]
        dcc_type: Option<String>,
        #[arg(long)]
        instance_id: Option<String>,
        #[arg(long, value_delimiter = ',')]
        require: Vec<String>,
        #[arg(long)]
        timeout_secs: Option<u64>,
        #[arg(long, default_value = "1")]
        interval_secs: u64,
    },
    /// Ask running DCC instances to re-scan installed skill paths.
    ReloadSkills {
        #[arg(long)]
        dcc_type: Option<String>,
        /// Full instance UUID or unique >=4-character prefix.
        #[arg(long)]
        instance_id: Option<String>,
    },
    /// Ask an instance to stop through its advertised safe-stop hook, or close
    /// an app that `start-instance` launched but that never registered.
    StopInstance {
        /// DCC type. Optional when `--operation-id` identifies the owner.
        #[arg(long, required_unless_present = "operation_id")]
        dcc_type: Option<String>,
        /// Full instance UUID or unique >=4-character prefix. Optional when
        /// `--operation-id` identifies the owner.
        #[arg(long, required_unless_present = "operation_id")]
        instance_id: Option<String>,
        #[arg(long)]
        expected_owner: Option<String>,
        #[arg(long)]
        expected_session: Option<String>,
        /// Restrict the stop to the instance launched and owned by this
        /// `start-instance` operation, or to the app it launched when that
        /// never registered.
        #[arg(long, value_name = "OPERATION_ID")]
        operation_id: Option<String>,
        /// Tell the host it may close even if work is unsaved. Pass it only
        /// after the user agreed to lose unsaved changes; hosts that cannot
        /// tell whether work is unsaved refuse to stop without it.
        #[arg(long)]
        discard_unsaved: bool,
    },
    /// Launch a project-bound DCC host and wait for readiness (zero-instance path).
    StartInstance {
        #[arg(long)]
        dcc_type: String,
        /// Absolute project root the launched host must bind to.
        #[arg(long, value_name = "PATH")]
        project: PathBuf,
        /// Converge on this exact instance instead of any instance bound to
        /// the project. Use it to disambiguate several live instances that all
        /// claim the same project.
        #[arg(long, value_name = "INSTANCE_ID")]
        instance_id: Option<String>,
        /// Explicit launch plan document. Defaults to the project receipt.
        #[arg(long, value_name = "PATH")]
        launch_plan: Option<PathBuf>,
        /// Require the launch plan to declare this exact version.
        #[arg(long)]
        version: Option<String>,
        /// Wait for terminal readiness instead of registration only.
        #[arg(long)]
        wait_ready: bool,
        /// Readiness bits required for terminal success.
        #[arg(long, value_delimiter = ',')]
        require: Vec<String>,
        #[arg(long)]
        timeout_secs: Option<u64>,
        #[arg(long, default_value = "1")]
        interval_secs: u64,
        /// Resolve and report the launch plan without spawning a process.
        #[arg(long)]
        dry_run: bool,
        /// Operator authorization to launch a GUI process.
        #[arg(long)]
        yes: bool,
    },
    /// Build an auditable DCC adapter installation plan.
    Install {
        /// Use a still-valid signed cache or the bundled catalog without checking online.
        #[arg(
            long,
            env = "MESHY_DCC_INSTALL_OFFLINE",
            value_parser = clap::builder::BoolishValueParser::new()
        )]
        offline: bool,
        #[arg(long)]
        dcc_type: String,
        /// Exact adapter package version; must match the catalog-pinned artifact.
        #[arg(long)]
        version: Option<String>,
        #[arg(long, env = "MESHY_DCC_CATALOG_PATH")]
        catalog: Option<PathBuf>,
        /// Python interpreter used for pip-based adapter package installs.
        #[arg(long, env = "MESHY_DCC_INSTALL_PYTHON")]
        python: Option<String>,
        /// Absolute DCC executable or application path for non-standard installs.
        #[arg(long, env = "MESHY_DCC_DCC_PATH")]
        dcc_path: Option<PathBuf>,
        /// Source checkout or internal package root containing an Adobe plugin.
        #[arg(long, env = "MESHY_DCC_PLUGIN_SOURCE")]
        plugin_source: Option<PathBuf>,
        /// Adobe UXP/CEP debug root. Use a studio-owned path in Internal deployments.
        #[arg(long, env = "MESHY_DCC_ADOBE_DEBUG_ROOT")]
        adobe_debug_root: Option<PathBuf>,
        /// Absolute project root to set up, for adapters that install into each project.
        #[arg(long)]
        project: Option<PathBuf>,
        /// Execute the install plan with consent gating.
        #[arg(long, short = 'x')]
        execute: bool,
        /// Emit the plan or execution report as one compact JSON document.
        #[arg(long)]
        json: bool,
    },
    /// Search and manage Meshy DCC marketplace sources.
    Marketplace {
        #[command(subcommand)]
        action: MarketplaceAction,
    },
    /// Validate local SKILL.md packages before loading them at runtime.
    Lint(LintArgs),
    /// Install the meshy-dcc Skill into agents' skill directories (the agents found on
    /// this computer, or --agent / --dir). Prints the plan unless --execute is given.
    AgentSkill(AgentSkillArgs),
    Components {
        #[command(subcommand)]
        action: crate::presentation::components_cmd::ComponentsAction,
    },
    /// Anonymous usage telemetry: status, preview, on, off, reset.
    Telemetry {
        #[command(subcommand)]
        action: crate::presentation::telemetry_cmd::TelemetryAction,
    },
    /// Check for and apply desktop binary updates (unavailable in client-only builds).
    Update {
        #[command(subcommand)]
        action: crate::presentation::update_cmd::UpdateAction,
    },
    /// Gateway lifecycle management.
    Gateway {
        #[command(subcommand)]
        action: Option<GatewayAction>,
        #[command(flatten)]
        daemon: GatewayDaemonCliArgs,
    },
    /// Run a per-DCC MCP server (aliases: `server`, `auto`).
    #[cfg(feature = "gateway")]
    #[command(visible_alias = "server", alias = "auto")]
    Serve(Box<meshy_dcc_server::cli::ServeArgs>),
    /// Run a per-DCC MCP server (unavailable in client-only builds).
    #[cfg(not(feature = "gateway"))]
    #[command(visible_alias = "server", alias = "auto")]
    Serve {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        _args: Vec<String>,
    },
    /// Run an out-of-process DCC sidecar worker.
    #[cfg(feature = "gateway")]
    Sidecar(Box<meshy_dcc_sidecar::SidecarArgs>),
    /// Run an out-of-process DCC sidecar worker (unavailable in client-only builds).
    #[cfg(not(feature = "gateway"))]
    Sidecar {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        _args: Vec<String>,
    },
    /// Bridge a stdio MCP server to HTTP/SSE/Streamable-HTTP.
    #[cfg(feature = "gateway")]
    Translate(Box<meshy_dcc_server::translate::TranslateArgs>),
    /// Bridge a stdio MCP server to HTTP/SSE/Streamable-HTTP (unavailable in client-only builds).
    #[cfg(not(feature = "gateway"))]
    Translate {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        _args: Vec<String>,
    },
    /// Replay or diff gateway traffic capture files.
    #[cfg(feature = "gateway")]
    Capture {
        #[command(subcommand)]
        action: meshy_dcc_server::capture::CaptureAction,
    },
    /// Replay or diff gateway traffic capture files (unavailable in client-only builds).
    #[cfg(not(feature = "gateway"))]
    Capture {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        _args: Vec<String>,
    },
    /// Query the public Meshy DCC adapter catalog (`search`, `describe`).
    Catalog {
        #[command(subcommand)]
        action: CatalogAction,
    },
    /// Sign in, inspect status, or sign out of Meshy OAuth 2.1 credentials.
    Auth {
        #[command(subcommand)]
        action: crate::presentation::auth_cmd::AuthAction,
    },
    /// Browse assets on your Meshy account through Hosted MCP.
    Assets {
        #[command(subcommand)]
        action: crate::presentation::auth_cmd::AssetsAction,
    },
    /// Import a Meshy CDN URL, Hosted MCP task, or local file into a live DCC instance.
    Import {
        /// Full instance UUID or unique >=4-character prefix of the target live DCC instance.
        #[arg(long)]
        instance_id: String,
        /// Signed Meshy CDN HTTPS URL to import.
        #[arg(long, conflicts_with_all = ["task_id", "path"])]
        url: Option<String>,
        /// Meshy task ID to resolve via Hosted MCP `download_model` and import.
        #[arg(long, conflicts_with_all = ["url", "path"], requires = "format")]
        task_id: Option<String>,
        /// Local model file path to import directly into the target DCC instance.
        #[arg(long, value_name = "PATH", conflicts_with_all = ["url", "task_id"])]
        path: Option<PathBuf>,
        /// Use matching images beside a loose model as texture maps. This can
        /// replace authored materials. ZIP imports use only bundled images.
        #[arg(long, requires = "path", conflicts_with_all = ["url", "task_id"])]
        sibling_textures: bool,
        /// Asset format (e.g. `glb`, `fbx`, `obj`). Required with `--task-id` and local ZIP archives.
        #[arg(long)]
        format: Option<String>,
        /// Optional display name for the imported asset.
        #[arg(long)]
        name: Option<String>,
        /// Conflict policy when the target host already has an open project.
        #[arg(
            long,
            default_value = "ask",
            value_parser = ["ask", "close_and_new", "import_resource"]
        )]
        conflict_policy: String,
        /// Override Meshy cloud region (`global` or `cn`) when using `--task-id`.
        #[arg(long, value_parser = ["global", "cn"])]
        region: Option<String>,
    },
    /// Install, inspect, or uninstall the background gateway service and `meshy-dcc://` handler.
    Service {
        #[command(subcommand)]
        action: crate::presentation::service_cmd::ServiceAction,
    },
    /// Validate and dispatch a `meshy-dcc://` URL (`import` or `open`).
    HandleUrl {
        /// Full `meshy-dcc://` URI to process.
        uri: String,
        /// Confirm execution without interactive prompting.
        #[arg(long)]
        yes: bool,
        /// With `--yes`: what to do when the target application has a project
        /// open. Without it the import stops and is refused with the choices.
        #[arg(
            long,
            requires = "yes",
            value_parser = ["ask", "close_and_new", "import_resource"]
        )]
        conflict_policy: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum UiControlAction {
    /// Capture the exact scoped DCC window and start its visible control session.
    Snapshot(UiControlArgs),
    /// Resolve a semantic control from the latest scoped snapshot.
    Find(UiControlArgs),
    /// Perform one scoped semantic, pointer, or keyboard action.
    Act(UiControlArgs),
    /// Start trajectory recording for the exact scoped window.
    RecordingStart(UiControlArgs),
    /// Read trajectory recording state for the exact scoped window.
    RecordingState(UiControlArgs),
    /// Finalize trajectory recording for the exact scoped window.
    RecordingStop(UiControlArgs),
    /// Wait for one semantic UI condition inside the scoped DCC window.
    Wait(UiControlArgs),
    /// Stop the scoped session and release its visible effects and input owner.
    Stop(UiControlArgs),
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct UiControlArgs {
    /// DCC type when more than one ready instance may expose UI Control.
    #[arg(long)]
    pub(crate) dcc_type: Option<String>,
    /// Full instance UUID or unique >=4-character prefix.
    #[arg(long)]
    pub(crate) instance_id: Option<String>,
    /// Operation arguments using the underlying ui-control tool schema.
    #[arg(long = "json", default_value = "{}")]
    pub(crate) arguments_json: String,
    /// Read operation arguments from a UTF-8 JSON file, or '-' for stdin.
    #[arg(long, value_name = "PATH", conflicts_with = "arguments_json")]
    pub(crate) json_file: Option<PathBuf>,
    /// Optional tool-call metadata such as agent context or lease owner.
    #[arg(long)]
    pub(crate) meta_json: Option<String>,
    /// Per-request timeout for the UI operation.
    #[arg(long, env = "MESHY_DCC_CLI_CALL_TIMEOUT_SECS")]
    pub(crate) timeout_secs: Option<u64>,
    /// Print the complete underlying MCP response, including the bounded UI tree.
    #[arg(long, default_value_t = false)]
    pub(crate) full_output: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct AgentSkillArgs {
    /// An agent's skills directory to use instead of the detected ones (repeatable).
    #[arg(long = "dir")]
    pub dirs: Vec<PathBuf>,
    /// An agent by its skills.sh id, such as `cursor` (repeatable); `*` lists every known agent.
    #[arg(long = "agent")]
    pub agents: Vec<String>,
    /// Remove the files this command installed.
    #[arg(long)]
    pub remove: bool,
    /// Apply the plan. Without it nothing is written.
    #[arg(long)]
    pub execute: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct LintArgs {
    /// Skill directory or directory tree to scan.
    #[arg(value_name = "PATH", required = true)]
    pub(crate) paths: Vec<PathBuf>,

    /// Maximum recursion depth below each PATH.
    #[arg(long, default_value = "2")]
    pub(crate) max_depth: usize,

    /// Exit non-zero when warnings are present.
    #[arg(long, default_value = "false")]
    pub(crate) warnings_as_errors: bool,
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct GatewayStartArgs {
    /// Defaults to the host of the gateway the CLI uses (`--base-url`,
    /// `MESHY_DCC_BASE_URL`, `MESHY_DCC_GATEWAY_PORT`), else 127.0.0.1.
    #[arg(long)]
    pub(crate) host: Option<String>,
    /// Defaults to the port of the gateway the CLI uses, else 19765.
    #[arg(long)]
    pub(crate) port: Option<u16>,
    #[arg(long)]
    pub(crate) name: Option<String>,
    #[arg(long)]
    pub(crate) registry_dir: Option<PathBuf>,
    #[arg(long, default_value = "127.0.0.1")]
    pub(crate) remote_host: String,
    /// Remote/LAN gateway port; 0 (the default) disables it.
    #[arg(long, default_value = "0")]
    pub(crate) remote_port: u16,
    /// A gateway started this way stays up without hosts (default `0`).
    #[arg(long, default_value_t = idle_timeout::CLI_DAEMON_START_DEFAULT)]
    pub(crate) gateway_idle_timeout_secs: u64,
    #[arg(long, env = "MESHY_DCC_GATEWAY_BIN")]
    pub(crate) gateway_bin: Option<PathBuf>,
    #[arg(long, default_value = "30")]
    pub(crate) wait_timeout_secs: u64,
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct GatewayStopArgs {
    /// Defaults to the gateway the CLI uses, like `gateway start`.
    #[arg(long)]
    pub(crate) host: Option<String>,
    #[arg(long)]
    pub(crate) port: Option<u16>,
    #[arg(long)]
    pub(crate) registry_dir: Option<PathBuf>,
    #[arg(long, default_value = "10")]
    pub(crate) wait_timeout_secs: u64,
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct GatewayStatusArgs {
    /// Defaults to the gateway the CLI uses, like `gateway start`.
    #[arg(long)]
    pub(crate) host: Option<String>,
    #[arg(long)]
    pub(crate) port: Option<u16>,
    #[arg(long)]
    pub(crate) registry_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct GatewayRestartArgs {
    #[command(flatten)]
    pub(crate) start: GatewayStartArgs,
    #[arg(long, default_value = "10")]
    pub(crate) stop_timeout_secs: u64,
}

#[derive(Debug, Subcommand)]
pub(crate) enum GatewayAction {
    /// Register a named remote gateway profile.
    Register {
        /// Gateway base URL, for example https://workstation.example:19293.
        url: String,
        /// Profile name to store.
        #[arg(long)]
        name: String,
    },
    /// List configured remote gateway profiles and the active selection.
    List,
    /// Select the active gateway profile (`local` switches back to local mode).
    Set {
        /// Profile name, or `local`.
        name: String,
    },
    /// Manage the local machine-wide gateway daemon.
    Daemon {
        #[command(subcommand)]
        action: GatewayDaemonAction,
    },
    /// Check gateway reachability; launch if it is not already running.
    Ensure(GatewayStartArgs),
    /// Start the gateway (alias for ensure with pidfile tracking).
    Start(GatewayStartArgs),
    /// Stop the running gateway (PID from pidfile).
    Stop(GatewayStopArgs),
    /// Restart the gateway (same as `gateway daemon restart`).
    Restart(GatewayRestartArgs),
    /// Query gateway health and process status.
    Status(GatewayStatusArgs),
}

#[derive(Debug, Subcommand)]
pub(crate) enum GatewayDaemonAction {
    /// Start the gateway daemon.
    Start(GatewayStartArgs),
    /// Restart the gateway daemon using pidfile-based stop/start.
    Restart(GatewayRestartArgs),
    /// Stop the gateway daemon.
    Stop(GatewayStopArgs),
    /// Query gateway daemon health and PID status.
    Status(GatewayStatusArgs),
}

pub(crate) fn resolve_query(query: Option<String>, query_terms: Vec<String>) -> Option<String> {
    query.or_else(|| {
        let joined = query_terms.join(" ");
        (!joined.is_empty()).then_some(joined)
    })
}

pub(crate) fn parse_marketplace_target(
    value: &str,
) -> anyhow::Result<meshy_dcc_catalog::CatalogTarget> {
    meshy_dcc_marketplace::parse_target(value).map_err(|_| {
        anyhow!("invalid marketplace target '{value}'; expected dcc|application|game|web:ID")
    })
}

pub(crate) fn parse_json_object(raw: &str, flag_name: &str) -> anyhow::Result<Value> {
    let value: Value =
        serde_json::from_str(raw).with_context(|| format!("{flag_name} must be valid JSON"))?;
    if value.is_object() {
        Ok(value)
    } else {
        anyhow::bail!("{flag_name} must be a JSON object")
    }
}

pub(crate) fn read_call_arguments(
    raw: &str,
    json_file: Option<&std::path::Path>,
) -> anyhow::Result<Value> {
    let Some(path) = json_file else {
        return parse_json_object(raw, "--json");
    };
    let contents = if path == std::path::Path::new("-") {
        let mut input = String::new();
        std::io::stdin()
            .read_to_string(&mut input)
            .context("failed to read --json-file - from stdin")?;
        input
    } else {
        std::fs::read_to_string(path)
            .with_context(|| format!("failed to read --json-file {}", path.display()))?
    };
    parse_json_object(&contents, "--json-file")
}

pub(crate) fn read_batch_request(
    raw: &str,
    steps: Option<&str>,
    json_file: Option<&std::path::Path>,
) -> anyhow::Result<Value> {
    if let Some(raw_steps) = steps {
        let calls: Value =
            serde_json::from_str(raw_steps).context("--steps must be a valid JSON array")?;
        if !calls.is_array() {
            anyhow::bail!("--steps must be a JSON array");
        }
        return Ok(serde_json::json!({"calls": calls}));
    }

    let request = read_call_arguments(raw, json_file)?;
    if request.get("calls").and_then(Value::as_array).is_none() {
        anyhow::bail!(
            "call --batch requires --steps JSON_ARRAY or a --json/--json-file object containing calls"
        );
    }
    Ok(request)
}

pub(crate) fn build_load_skill_request(
    skill_name: Option<String>,
    dcc_type: Option<String>,
    dcc: Option<String>,
    instance_id: Option<String>,
    activate_groups: Option<bool>,
    request_json: Option<String>,
) -> anyhow::Result<LoadSkillRequest> {
    if let Some(raw) = request_json {
        if skill_name.is_some()
            || dcc_type.is_some()
            || dcc.is_some()
            || instance_id.is_some()
            || activate_groups.is_some()
        {
            anyhow::bail!("load-skill --json cannot be combined with positional or routing flags");
        }
        return Ok(LoadSkillRequest {
            body: parse_json_object(&raw, "--json")?,
        });
    }

    let skill_name = skill_name
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("load-skill requires SKILL_NAME unless --json is provided")
        })?;

    let mut body = Map::new();
    body.insert("skill_name".to_string(), Value::String(skill_name));
    if let Some(dcc_type) = dcc_type {
        body.insert("dcc_type".to_string(), Value::String(dcc_type));
    }
    if let Some(dcc) = dcc {
        body.insert("dcc".to_string(), Value::String(dcc));
    }
    if let Some(instance_id) = instance_id {
        body.insert("instance_id".to_string(), Value::String(instance_id));
    }
    if let Some(activate_groups) = activate_groups {
        body.insert("activate_groups".to_string(), Value::Bool(activate_groups));
    }
    Ok(LoadSkillRequest {
        body: Value::Object(body),
    })
}

pub(crate) fn endpoint_for_mcp(raw: &str) -> String {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.ends_with("/mcp") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/mcp")
    }
}

pub(crate) fn command_has_distinct_per_timeout(
    command: &Command,
    global_timeout_secs: Option<u64>,
) -> bool {
    let per_command_timeout = match command {
        Command::Smoke { timeout_secs, .. }
        | Command::Call { timeout_secs, .. }
        | Command::CallBatch { timeout_secs, .. }
        | Command::WaitReady { timeout_secs, .. }
        | Command::StartInstance { timeout_secs, .. } => *timeout_secs,
        Command::UiControl { action } => action.timeout_secs(),
        _ => None,
    };

    matches!(
        (global_timeout_secs, per_command_timeout),
        (Some(global), Some(per_command)) if global != per_command
    )
}

pub(crate) fn command_has_configured_timeout_env(command: &Command) -> bool {
    matches!(
        command,
        Command::Call { .. } | Command::CallBatch { .. } | Command::UiControl { .. }
    ) && std::env::var_os("MESHY_DCC_CLI_CALL_TIMEOUT_SECS").is_some()
}
