//! Structured import diagnostics for the website: what a failed job adds to
//! its `details` (`raw_error`, `exception_type`), the target's versions, and
//! an empty import reported as `readback_empty`.
//!
//! Every value comes from a fixed list or passes a strict pattern; anything
//! else becomes `<prefix>:other` or is left out. Nothing free-form reaches
//! the website: no message, scene or object name, file name, path, user
//! name, ticket or token, and no text cleaned up into a token.

use serde_json::Value;

use meshy_dcc_gateway::import::ImportDiagnostics;

/// Longest `raw_error`, in ASCII characters.
pub const MAX_RAW_ERROR_LEN: usize = 64;

/// The connector's code for an import that finished without adding anything.
const NOTHING_IMPORTED: &str = "nothing_imported";

/// The gateway's error kinds of an import call, as `svc:<kind>` reports
/// them; any other is `svc:other`.
pub(crate) const SERVICE_ERROR_KINDS: &[&str] = &[
    "affinity-violation",
    "ambiguous",
    "backend-error",
    "bad-request",
    "discovery-only-tool",
    "host-busy",
    "host-died",
    "instance-leased",
    "instance-offline",
    "invalid-params",
    "lease-owner-mismatch",
    "middleware-error",
    "not-applied",
    "not-found",
    "not-ready",
    "outcome-unknown",
    "policy-denied",
    "queue-overloaded",
    "skill-not-loaded",
    "thread-affinity-violation",
    "timeout",
    "unauthorized",
    "unknown-slug",
    "unsafe-backend-target",
];

/// Why a host start stopped, as the lifecycle names it; `launch:<state>`.
pub(crate) const LAUNCH_BLOCKING_STATES: &[&str] = &[
    "adapter_bootstrap",
    "ambiguous_reuse",
    "authorization_required",
    "cancelled",
    "invalid_launch_plan",
    "launch_failed",
    "launch_plan_missing",
    "license",
    "missing_executable",
    "modal_dialog",
    "project_lock",
    "project_marker_missing",
    "project_not_found",
    "restart_required",
    "version_mismatch",
];

/// What a failed job tells the website beyond its code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Diagnosis {
    /// The code the website gets instead of the job's own, with its message.
    pub code: Option<(&'static str, &'static str)>,
    pub raw_error: Option<String>,
    pub exception_type: Option<String>,
}

/// The diagnosis of a job that ended with `code` in `stage`. `details` are
/// the job's own (`details.stage` of a download failure).
#[must_use]
pub fn diagnose(
    code: &str,
    stage: &str,
    details: Option<&Value>,
    diagnostics: Option<&ImportDiagnostics>,
) -> Diagnosis {
    let mut diagnosis = Diagnosis::default();
    let Some(diagnostics) = diagnostics else {
        return diagnosis;
    };
    if let Some(result) = &diagnostics.tool_result {
        let answer = ConnectorAnswer::read(result);
        if code == "import_failed" && answer.error.as_deref() == Some(NOTHING_IMPORTED) {
            diagnosis.code = Some((
                "readback_empty",
                "the connector finished the import but added nothing to the scene",
            ));
            diagnosis.raw_error = raw_error("adapter", NOTHING_IMPORTED);
            return diagnosis;
        }
        if code == "readback_empty" {
            diagnosis.raw_error = raw_error("readback", "empty_nodes");
            return diagnosis;
        }
        (diagnosis.raw_error, diagnosis.exception_type) = answer.raw_error();
        return diagnosis;
    }
    if code == "readback_empty" {
        diagnosis.raw_error = raw_error("readback", "empty_nodes");
    } else if let Some(kind) = &diagnostics.service_error {
        let kind = SERVICE_ERROR_KINDS
            .iter()
            .find(|known| **known == kind.as_str())
            .copied()
            .unwrap_or("other");
        diagnosis.raw_error = raw_error("svc", kind);
    } else if let Some(cause) = diagnostics.cause {
        diagnosis.raw_error = cause_raw_error(cause, stage, details);
    } else if let Some(status) = diagnostics.http_status.filter(|s| (100..=599).contains(s)) {
        diagnosis.raw_error = raw_error("cdn_http", &status.to_string());
    }
    diagnosis
}

/// `raw_error` for a step of the import service that failed.
fn cause_raw_error(cause: &str, stage: &str, details: Option<&Value>) -> Option<String> {
    let (prefix, token) = match cause {
        // The start failed before or apart from running the host.
        "launch_error" => ("launch", "start_error"),
        "launch_timeout" => ("launch", "start_timeout"),
        "launch_not_ready" => ("launch", "start_failed"),
        "no_instance_id" => ("launch", "no_instance_id"),
        "invalid_instance_id" => ("launch", "invalid_instance_id"),
        "registration_timeout" => ("launch", "register_timeout"),
        "instance_closed" => match stage {
            "launching_host" => ("host", "closed_before_declare"),
            "awaiting_account" => ("host", "closed_during_account_wait"),
            _ => ("host", "not_live"),
        },
        "skill_load_timeout" => ("host", "skill_load_timeout"),
        "unsafe_target" => ("host", "unsafe_target"),
        "prepare_timeout" => ("redeem", "prepare_timeout"),
        "download_timeout" => {
            let step = details
                .and_then(|details| details.get("stage"))
                .and_then(Value::as_str);
            match step {
                Some("redeem") => ("redeem", "budget_timeout"),
                _ => ("cdn", "budget_timeout"),
            }
        }
        "download_error" => ("cdn", "network"),
        "abandoned" => ("job", "abandoned"),
        state if LAUNCH_BLOCKING_STATES.contains(&state) => ("launch", state),
        _ => ("job", "other"),
    };
    raw_error(prefix, token)
}

/// `<prefix>:<token>`, when it is plain ASCII (`[A-Za-z0-9_:-]`) and at
/// most [`MAX_RAW_ERROR_LEN`] long.
fn raw_error(prefix: &str, token: &str) -> Option<String> {
    let raw = format!("{prefix}:{token}");
    let plain = raw.len() <= MAX_RAW_ERROR_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-'));
    plain.then_some(raw)
}

/// A connector's error code: `^[a-z][a-z0-9_]{1,47}$`.
fn is_error_code(code: &str) -> bool {
    let mut bytes = code.bytes();
    (2..=48).contains(&code.len())
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// An exception class name: `^[A-Z][A-Za-z0-9_]{1,47}$`.
fn is_class_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    (2..=48).contains(&name.len())
        && bytes.next().is_some_and(|b| b.is_ascii_uppercase())
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// What the website may learn from a connector's answer to an import call
/// that did not import: its error code, the class of the exception it
/// caught and the code of a question it asked, each only when it fits its
/// pattern; never a message.
#[derive(Debug, Default)]
struct ConnectorAnswer {
    /// The answer holds an import result (`success` or `imported_nodes`).
    has_result: bool,
    /// `error`, when it is a code; a class name there is `exception`.
    error: Option<String>,
    exception: Option<String>,
    needs_action: Option<String>,
}

impl ConnectorAnswer {
    /// Read `raw`, the tool call's answer: a gateway call (`output`), an MCP
    /// result (`structuredContent` or JSON text in `content`) or the
    /// connector's own result, with its `ImportToSceneResult` in `context`
    /// or `data`.
    fn read(raw: &Value) -> Self {
        let raw = raw
            .get("output")
            .filter(|_| raw.get("slug").is_some())
            .unwrap_or(raw);
        let payload = payload(raw);
        let result = ["context", "data"]
            .iter()
            .filter_map(|key| payload.get(*key))
            .find(|inner| inner.get("success").is_some() || inner.get("imported_nodes").is_some())
            .unwrap_or(&payload);
        let mut answer = Self {
            has_result: result.get("success").is_some() || payload.get("success").is_some(),
            ..Self::default()
        };
        if let Some(error) = text(payload.get("error")).or_else(|| text(result.get("error"))) {
            if is_error_code(error) {
                answer.error = Some(error.to_string());
            } else if is_class_name(error) {
                answer.exception = Some(error.to_string());
            }
        }
        let exception = [
            payload.pointer("/_meta/dcc.error/type"),
            result.get("error_type"),
            payload.pointer("/context/error_type"),
        ]
        .into_iter()
        .filter_map(text)
        .find(|name| is_class_name(name));
        if let Some(exception) = exception {
            answer.exception = Some(exception.to_string());
        }
        answer.needs_action = text(result.pointer("/extra/needs_action/code"))
            .filter(|code| is_error_code(code))
            .map(str::to_string);
        answer
    }

    /// `raw_error`, in order: the connector's code, the class of the
    /// exception it caught, the question it asked, no result at all,
    /// anything else; and `exception_type`, the exception's class whenever
    /// the connector caught one.
    fn raw_error(self) -> (Option<String>, Option<String>) {
        if let Some(error) = self.error {
            return (raw_error("adapter", &error), self.exception);
        }
        if let Some(exception) = self.exception {
            return (raw_error("exc", &exception), Some(exception));
        }
        if let Some(code) = self.needs_action {
            return (raw_error("needs_action", &code), None);
        }
        if !self.has_result {
            return (raw_error("adapter", "empty_envelope"), None);
        }
        (raw_error("adapter", "other"), None)
    }
}

/// `value` as trimmed text, when it is a string.
fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).map(str::trim)
}

/// The object a tool call's answer holds: `structuredContent`, else the
/// first JSON object in a text `content` item, else the answer itself.
fn payload(raw: &Value) -> Value {
    if let Some(structured) = raw.get("structuredContent").filter(|v| v.is_object()) {
        return structured.clone();
    }
    raw.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .find(Value::is_object)
        .unwrap_or_else(|| raw.clone())
}

/// A host version as the website takes it: its leading numbers
/// (`^\d{1,6}(\.\d{1,6}){0,3}$`), without a build suffix (`6000.0.23f1` is
/// `6000.0.23`).
#[must_use]
pub fn host_version(version: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in version.trim().split('.').take(4) {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() || digits.len() > 6 {
            break;
        }
        let whole = digits.len() == part.len();
        parts.push(digits);
        if !whole {
            break;
        }
    }
    (!parts.is_empty()).then(|| parts.join("."))
}

/// A connector version as the website takes it:
/// `^\d{1,6}(\.\d{1,6}){0,3}([-+][0-9A-Za-z.]{1,16})?$`, else none.
#[must_use]
pub fn adapter_version(version: &str) -> Option<String> {
    let version = version.trim();
    let (numbers, suffix) = match version.find(['-', '+']) {
        Some(at) => (&version[..at], Some(&version[at + 1..])),
        None => (version, None),
    };
    let parts: Vec<&str> = numbers.split('.').collect();
    let numbers_fit = parts.len() <= 4
        && parts
            .iter()
            .all(|part| (1..=6).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()));
    let suffix_fits = suffix.is_none_or(|suffix| {
        (1..=16).contains(&suffix.len())
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.')
    });
    (numbers_fit && suffix_fits).then(|| version.to_string())
}
