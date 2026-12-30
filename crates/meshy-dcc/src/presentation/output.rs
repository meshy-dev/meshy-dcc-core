//! ADR 018 CLI output contract: unified error envelope, semantic exit codes,
//! four-channel output (human/json/ndjson/toon), and stdout/stderr separation.
//!
//! ## Normative layers
//! 1. `OutputFormat` — `Human`, `Json`, `Ndjson`, `Toon` + TTY auto-detection
//! 2. `OutputWriter` — stdout=data, stderr=diagnostics
//! 3. `ExitCode` — semantic 0-7 per ADR 018
//! 4. `ErrorEnvelope` — unified structured error payload

use std::io::{IsTerminal, Write};

use anyhow::Context;
use serde::Serialize;
use serde_json::{Map, Value};

pub(crate) fn to_json(value: impl Serialize) -> anyhow::Result<Value> {
    serde_json::to_value(value).context("failed to serialize command output")
}

pub(crate) fn exit_code_to_error_code(exit_code: ExitCode) -> &'static str {
    match exit_code {
        ExitCode::Success => "OK",
        ExitCode::GeneralError => "GENERAL_ERROR",
        ExitCode::InvalidInput => "INVALID_INPUT",
        ExitCode::Unavailable => "UNAVAILABLE",
        ExitCode::Timeout => "TIMEOUT",
        ExitCode::Cancelled => "CANCELLED",
        ExitCode::PermissionDenied => "PERMISSION_DENIED",
        ExitCode::Conflict => "CONFLICT",
    }
}

// ---------------------------------------------------------------------------
// OutputFormat
// ---------------------------------------------------------------------------

/// Output format for humans, scripts, streams, and token-efficient agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// Human-readable (default when TTY detected).
    Human,
    /// Compact machine-readable JSON on stdout.
    Json,
    /// Newline-delimited JSON stream on stdout.
    Ndjson,
    /// Compact TOON for token-efficient agent consumption.
    Toon,
}

impl OutputFormat {
    /// Parse from `--output` flag value.
    pub fn from_flag(s: &str) -> Result<Self, String> {
        match s.to_lowercase().as_str() {
            "human" | "pretty" => Ok(Self::Human),
            "json" => Ok(Self::Json),
            "ndjson" => Ok(Self::Ndjson),
            "toon" => Ok(Self::Toon),
            other => Err(format!(
                "invalid output format '{other}'; expected human, json, ndjson, or toon"
            )),
        }
    }

    /// Auto-detect: `Human` when stdout is a TTY, `Json` otherwise.
    pub fn auto_detect() -> Self {
        if std::io::stdout().is_terminal() {
            Self::Human
        } else {
            Self::Json
        }
    }
}

// ---------------------------------------------------------------------------
// ExitCode
// ---------------------------------------------------------------------------

/// Semantic exit codes per ADR 018 § Exit Codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ExitCode {
    /// 0 — command completed successfully.
    Success = 0,
    /// 1 — general / unclassified error.
    GeneralError = 1,
    /// 2 — invalid user input (bad args, missing required value).
    InvalidInput = 2,
    /// 3 — remote service unavailable (connection refused, 503, gateway down).
    Unavailable = 3,
    /// 4 — operation timed out.
    Timeout = 4,
    /// 5 — cancelled by signal (SIGINT / Ctrl-C).
    Cancelled = 5,
    /// 6 — permission denied / forbidden (401, 403, ACL reject).
    PermissionDenied = 6,
    /// 7 — resource conflict / precondition failed (409, duplicate).
    Conflict = 7,
}

impl ExitCode {
    /// Map from HTTP status code ranges.
    pub fn from_http_status(status: u16) -> Self {
        match status {
            200..=299 => Self::Success,
            400 => Self::InvalidInput,
            401 | 403 => Self::PermissionDenied,
            404 => Self::InvalidInput,
            408 => Self::Timeout,
            409 => Self::Conflict,
            429 => Self::Unavailable,
            500..=599 => Self::Unavailable,
            _ => Self::GeneralError,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

// ---------------------------------------------------------------------------
// ErrorEnvelope
// ---------------------------------------------------------------------------

/// Unified error envelope per ADR 018 § Error Envelope.
///
/// All CLI error output is serialised through this struct and written to
/// stderr (human) or stdout (json/ndjson).
#[derive(Debug, Clone, Serialize)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorBody {
    /// Machine-readable error code (e.g. "INVALID_INPUT").
    pub code: String,
    /// Human-readable description.
    pub message: String,
    /// Semantic exit code (0-7).
    pub exit_code: i32,
    /// Whether the caller can safely retry.
    pub retryable: bool,
    /// Optional structured details (stack, input, request id, etc.).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ErrorEnvelope {
    pub fn new(code: impl Into<String>, message: impl Into<String>, exit_code: ExitCode) -> Self {
        Self {
            error: ErrorBody {
                code: code.into(),
                message: message.into(),
                exit_code: exit_code.as_i32(),
                retryable: false,
                details: None,
            },
        }
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.error.retryable = retryable;
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.error.details = Some(details);
        self
    }
}

/// Classify an error that ended a command: a known refusal, an HTTP status
/// with the peer's own `reason` (a host refusing to stop, say), an
/// unreachable peer, or a failed call to Meshy's cloud. Anything else is
/// `GENERAL_ERROR`.
pub fn error_envelope(error: &anyhow::Error) -> ErrorEnvelope {
    use crate::application::client::ClientError;
    use crate::domain::refusal::{Refusal, RefusalKind};
    use crate::infra::http::HttpError;
    use meshy_dcc_gateway_ensure::open_apps;

    let message = format!("{error:#}");
    if let Some(refusal) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<Refusal>())
    {
        let (code, exit_code) = match refusal.kind {
            RefusalKind::InvalidInput => ("INVALID_INPUT", ExitCode::InvalidInput),
            RefusalKind::NotFound => ("NOT_FOUND", ExitCode::InvalidInput),
            RefusalKind::Unavailable => ("UNAVAILABLE", ExitCode::Unavailable),
            RefusalKind::Conflict => ("CONFLICT", ExitCode::Conflict),
        };
        let mut details = match &refusal.details {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        details.insert("reason".into(), Value::String(refusal.reason.into()));
        return ErrorEnvelope::new(code, message, exit_code)
            .with_retryable(refusal.kind == RefusalKind::Unavailable)
            .with_details(Value::Object(details));
    }

    if let Some(open) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<open_apps::AppsOpen>())
    {
        return ErrorEnvelope::new("CONFLICT", message, ExitCode::Conflict).with_details(
            serde_json::json!({ "reason": open_apps::APPS_OPEN, "processes": open.apps }),
        );
    }

    #[cfg(feature = "meshy-cloud")]
    if let Some(envelope) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<meshy_dcc_cloud::CloudError>())
        .and_then(|cloud| super::cloud_error::cloud_error_envelope(cloud, &message))
    {
        return envelope;
    }

    let http = error.chain().find_map(|cause| {
        cause.downcast_ref::<HttpError>().or_else(|| {
            cause
                .downcast_ref::<ClientError>()
                .and_then(|client| match client {
                    ClientError::Http(http) => Some(http),
                    ClientError::Protocol(_) => None,
                })
        })
    });
    match http {
        Some(HttpError::Status { status, body }) => {
            let exit_code = ExitCode::from_http_status(status.as_u16());
            let mut details = match serde_json::from_str::<Value>(body) {
                Ok(Value::Object(map)) => map,
                _ => Map::new(),
            };
            // The gateway nests its errors as {"error": {"kind", "message", ...}}.
            let nested = details.get("error").and_then(Value::as_object).cloned();
            let peer_message = nested
                .as_ref()
                .and_then(|error| error.get("message").and_then(Value::as_str))
                .or_else(|| {
                    ["detail", "message"]
                        .iter()
                        .find_map(|key| details.get(*key).and_then(Value::as_str))
                })
                .map(str::to_string);
            if let Some(kind) = nested
                .as_ref()
                .and_then(|error| error.get("kind").and_then(Value::as_str))
            {
                details
                    .entry("reason")
                    .or_insert_with(|| Value::String(kind.replace('-', "_")));
            }
            details.insert("http_status".into(), Value::from(status.as_u16()));
            // A call the host may still be running must not be repeated.
            let outcome_unknown =
                details.get("reason").and_then(Value::as_str) == Some("outcome_unknown");
            ErrorEnvelope::new(
                exit_code_to_error_code(exit_code),
                peer_message.unwrap_or(message),
                exit_code,
            )
            .with_retryable(
                !outcome_unknown && matches!(exit_code, ExitCode::Unavailable | ExitCode::Timeout),
            )
            .with_details(Value::Object(details))
        }
        // A tool call that timed out here can still run in the host, so its
        // outcome is unknown and repeating it may apply a write twice.
        Some(HttpError::Request(request))
            if request.is_timeout()
                && request.url().is_some_and(|url| {
                    url.path().ends_with("/v1/call") || url.path().ends_with("/v1/call_batch")
                }) =>
        {
            ErrorEnvelope::new("TIMEOUT", message, ExitCode::Timeout)
                .with_retryable(false)
                .with_details(serde_json::json!({
                    "reason": "outcome_unknown",
                    "hint": "The call may still run in the host. Read the scene back before repeating it.",
                }))
        }
        Some(HttpError::Request(request)) if request.is_timeout() => {
            ErrorEnvelope::new("TIMEOUT", message, ExitCode::Timeout).with_retryable(true)
        }
        Some(HttpError::Request(request)) if request.is_connect() => {
            ErrorEnvelope::new("UNAVAILABLE", message, ExitCode::Unavailable).with_retryable(true)
        }
        _ => ErrorEnvelope::new("GENERAL_ERROR", message, ExitCode::GeneralError),
    }
}

pub(crate) fn failure_envelope(value: &Value, exit_code: ExitCode) -> ErrorEnvelope {
    let payload = [
        value.pointer("/result/structuredContent"),
        // `call --wait`: the job's terminal result.
        value.pointer("/structuredContent/result"),
        value.get("output"),
        value.get("structuredContent"),
        value.get("result"),
    ]
    .into_iter()
    .flatten()
    .find(|candidate| candidate.is_object())
    .unwrap_or(value);

    let text = |pointers: &[&str]| {
        pointers
            .iter()
            .find_map(|pointer| payload.pointer(pointer).and_then(Value::as_str))
            .filter(|text| !text.trim().is_empty())
    };
    let message = text(&["/message", "/error/message", "/_meta/dcc.error/message"])
        .unwrap_or("command failed")
        .to_string();
    let reason = text(&[
        "/context/reason",
        "/reason",
        "/error/reason",
        "/details/reason",
    ])
    .unwrap_or("command_failed")
    .to_string();
    // The host dropped the call before it started: repeating it is safe.
    let not_applied = reason == "not_applied";

    let mut details = Map::new();
    details.insert("reason".to_string(), Value::String(reason));
    for (name, pointers) in [
        ("error", &["/error"][..]),
        (
            "error_type",
            &[
                "/context/error_type",
                "/_meta/dcc.error/type",
                "/error_type",
            ][..],
        ),
        (
            "message",
            &["/_meta/dcc.error/message", "/context/error_message"][..],
        ),
        (
            "traceback",
            &["/context/traceback", "/_meta/dcc.error/traceback"][..],
        ),
    ] {
        if let Some(value) = text(pointers) {
            details.insert(name.to_string(), Value::String(value.to_string()));
        }
    }

    // Errors go to stderr on their own, so a failed start repeats there what
    // tells refused input from a host that may still be starting.
    if value["source"] == "local_start_instance" && value["reason"].is_string() {
        for name in [
            "category",
            "input",
            "blocking_state",
            "launched",
            "operation_id",
            "converged_on_operation_id",
            "instance_id",
            "pid",
        ] {
            if name == "operation_id" && value["input"].is_object() {
                // A rejected request has no operation to look up.
                continue;
            }
            if let Some(value) = value.get(name).filter(|value| !value.is_null()) {
                details.insert(name.to_string(), value.clone());
            }
        }
    }

    ErrorEnvelope::new(exit_code_to_error_code(exit_code), message, exit_code)
        .with_retryable(not_applied)
        .with_details(Value::Object(details))
}

// ---------------------------------------------------------------------------
// OutputWriter
// ---------------------------------------------------------------------------

/// Contract-aware writer: routes data to stdout and diagnostics to stderr.
///
/// - **Human mode**: pretty-printed data on stdout, errors on stderr.
/// - **Json mode**: compact JSON on stdout, errors on stderr.
/// - **Ndjson mode**: one JSON object per line on stdout, errors on stderr.
/// - **Toon mode**: compact TOON on stdout and stderr for agent consumption.
pub struct OutputWriter {
    format: OutputFormat,
}

impl OutputWriter {
    pub fn new(format: OutputFormat) -> Self {
        Self { format }
    }

    /// Write successful data to stdout.
    pub fn write_data(&self, value: &Value) -> anyhow::Result<()> {
        let mut stdout = std::io::stdout().lock();
        match self.format {
            OutputFormat::Human if is_list_payload(value) => print_list_pretty(value),
            format => {
                writeln!(stdout, "{}", serialize_value(format, value)?)?;
            }
        }
        stdout.flush()?;
        Ok(())
    }

    /// Write an error envelope to stderr (always, per ADR 018 stdout/stderr
    /// separation: stdout=data, stderr=diagnostics including errors).
    ///
    /// In json/ndjson mode the envelope is still written as compact JSON to
    /// stderr so consuming tooling can capture it separately from data on
    /// stdout.
    pub fn write_error(&self, envelope: &ErrorEnvelope) -> anyhow::Result<()> {
        let payload = match self.format {
            OutputFormat::Toon => toon_format::encode_default(&serde_json::to_value(envelope)?)?,
            _ => serde_json::to_string(&envelope)?,
        };
        let mut stderr = std::io::stderr().lock();
        match self.format {
            OutputFormat::Human => {
                writeln!(
                    stderr,
                    "error [{}]: {}",
                    envelope.error.code, envelope.error.message
                )?;
                if let Some(ref details) = envelope.error.details {
                    writeln!(
                        stderr,
                        "  details: {}",
                        serde_json::to_string_pretty(details)?
                    )?;
                }
            }
            OutputFormat::Json | OutputFormat::Ndjson | OutputFormat::Toon => {
                writeln!(stderr, "{payload}")?;
            }
        }
        stderr.flush()?;
        Ok(())
    }

    /// Write a diagnostic message (always to stderr regardless of format).
    pub fn diagnostic(&self, msg: &str) -> anyhow::Result<()> {
        let mut stderr = std::io::stderr().lock();
        writeln!(stderr, "{msg}")?;
        stderr.flush()?;
        Ok(())
    }

    pub fn format(&self) -> OutputFormat {
        self.format
    }
}

fn serialize_value(format: OutputFormat, value: &Value) -> anyhow::Result<String> {
    match format {
        OutputFormat::Human => Ok(serde_json::to_string_pretty(value)?),
        OutputFormat::Json | OutputFormat::Ndjson => Ok(serde_json::to_string(value)?),
        OutputFormat::Toon => Ok(toon_format::encode_default(value)?),
    }
}

// ---------------------------------------------------------------------------
// Pretty-print helpers (human mode)
// ---------------------------------------------------------------------------

fn is_list_payload(value: &Value) -> bool {
    value.get("instances").is_some() && value.get("gateway").is_some()
}

fn print_list_pretty(value: &Value) {
    let gateway = value.get("gateway").unwrap_or(&Value::Null);
    println!("Gateway");
    if let Some(current) = gateway.get("current").filter(|v| !v.is_null()) {
        println!(
            "  owner      {}",
            gateway_summary(
                current,
                current
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("active")
            )
        );
    } else if let Some(error) = gateway.get("error").and_then(Value::as_str) {
        println!("  owner      unknown ({error})");
    } else {
        println!("  owner      unknown");
    }

    let candidates = gateway
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if candidates.is_empty() {
        println!("  candidates none");
    } else {
        println!("  candidates");
        for candidate in candidates {
            println!("    {}", gateway_summary(&candidate, "challenger"));
        }
    }

    println!();
    if let Some(note) = read_only_snapshot_note(value) {
        println!("{note}");
    }
    println!("Instances");
    let instances = value
        .get("instances")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if instances.is_empty() {
        println!("  none");
        return;
    }
    for instance in instances {
        let dcc = instance
            .get("dcc_type")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let short = instance
            .get("instance_short")
            .or_else(|| instance.get("instance_id"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let name = instance
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let pid = instance
            .get("pid")
            .and_then(Value::as_u64)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".to_string());
        let status = instance
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("available");
        let mcp_url = instance
            .get("mcp_url")
            .and_then(Value::as_str)
            .unwrap_or("-");
        println!("  {dcc:<12} {short:<12} {status:<12} pid={pid:<8} name={name} mcp={mcp_url}");
    }
}

/// A local `list` that could not write the registry shows the read-only
/// snapshot instead; say so, since dead rows stay listed under `dead`.
fn read_only_snapshot_note(value: &Value) -> Option<String> {
    if value.get("read_only").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let reason = value
        .get("read_only_reason")
        .and_then(Value::as_str)
        .unwrap_or("the registry could not be written");
    Some(format!(
        "Read-only registry snapshot: nothing was evicted ({reason})"
    ))
}

fn gateway_summary(value: &Value, fallback_role: &str) -> String {
    let name = value
        .get("name")
        .or_else(|| value.get("display_name"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let role = value
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or(fallback_role);
    let pid = value
        .get("pid")
        .and_then(Value::as_u64)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_string());
    let dcc = value
        .get("adapter_dcc")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let version = value
        .get("adapter_version")
        .or_else(|| value.get("version"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let host = value.get("host").and_then(Value::as_str).unwrap_or("-");
    let port = value
        .get("port")
        .and_then(Value::as_u64)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_string());
    format!("{name} role={role} pid={pid} dcc={dcc} version={version} addr={host}:{port}")
}

#[cfg(test)]
mod tests;
