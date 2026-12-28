//! Anonymous website, link and library import counts. Never copy request
//! fields or response text into a counter. Check the dimensions again when
//! reading counters left by a previous version.
use crate::diagnostics::{self, adapter_version, diagnose};
use meshy_dcc_gateway::{
    import::ImportEvent,
    telemetry::{Counters, host_type, sample_at, sample_rows},
};
use serde_json::{Value, json};
use std::time::SystemTime;

const REASONS: &[&str] = &[
    "invalid_payload",
    "unknown_field",
    "forbidden_field",
    "invalid_dcc_type",
    "missing_ticket",
    "invalid_ticket",
    "invalid_request_id",
    "invalid_instance_id",
    "invalid_name",
    "invalid_auto_launch_confirmed",
    "request_id_conflict",
    "origin_not_allowed",
    "host_not_allowed",
    "import_not_enabled",
    "instance_not_found",
    "ambiguous_instance",
    "adapter_not_installed",
    "adapter_upgrade_required",
    "adapter_capability_invalid",
    "core_upgrade_required",
    "import_not_supported",
    "project_host_not_running",
    "host_not_running",
    "host_restart_required",
    "launch_failed",
    "launch_timeout",
    "instance_offline",
    "account_not_linked",
    "account_reauth_required",
    "account_mismatch",
    "ticket_expired",
    "no_common_format",
    "animation_not_supported",
    "multiple_animations_not_supported",
    "download_not_allowed",
    "download_failed",
    "invalid_url",
    "file_too_large",
    "blocked_redirect",
    "unsafe_archive",
    "decompression_bomb",
    "asset_format_mismatch",
    "staging_io_error",
    "outcome_unknown",
    "import_failed",
    "readback_empty",
    "project_already_open",
    "cancelled",
    "internal_error",
    "invalid_link",
    "payload_too_large",
    "invalid_conflict_policy",
    "invalid_format",
    "unsupported_format",
    "invalid_animation",
    "action_expired",
    "staged_asset_unavailable",
];

fn valid_raw(raw: &str) -> bool {
    if raw.len() > diagnostics::MAX_RAW_ERROR_LEN {
        return false;
    }
    let Some((prefix, token)) = raw.split_once(':') else {
        return false;
    };
    match prefix {
        // A bare username or ticket could also fit the website's code
        // syntax. Only known connector codes and exception classes leave here.
        "adapter" => matches!(
            token,
            "invalid_arguments"
                | "invalid_descriptor"
                | "invalid_placement"
                | "unsupported_format"
                | "host_unavailable"
                | "plugin_unavailable"
                | "bridge_unavailable"
                | "copy_failed"
                | "no_document"
                | "no_open_scene"
                | "nothing_imported"
                | "merge_failed"
                | "timeout"
                | "outcome_unknown"
                | "import_failed"
                | "error"
                | "empty_envelope"
                | "other"
        ),
        "exc" => matches!(
            token,
            "RuntimeError"
                | "PermissionError"
                | "ValueError"
                | "TypeError"
                | "AttributeError"
                | "IndexError"
                | "KeyError"
                | "OSError"
                | "IOError"
                | "FileNotFoundError"
                | "TimeoutError"
                | "ImportError"
                | "ModuleNotFoundError"
                | "NotImplementedError"
                | "AssertionError"
                | "ReferenceError"
                | "Exception"
                | "other"
        ),
        "svc" => token == "other" || diagnostics::SERVICE_ERROR_KINDS.contains(&token),
        "launch" => {
            diagnostics::LAUNCH_BLOCKING_STATES.contains(&token)
                || matches!(
                    token,
                    "start_error"
                        | "start_timeout"
                        | "start_failed"
                        | "no_instance_id"
                        | "invalid_instance_id"
                        | "register_timeout"
                )
        }
        "cdn_http" => {
            token.len() == 3
                && token
                    .parse::<u16>()
                    .is_ok_and(|status| (100..=599).contains(&status))
        }
        "host" => matches!(
            token,
            "closed_before_declare"
                | "closed_during_account_wait"
                | "not_live"
                | "skill_load_timeout"
                | "unsafe_target"
        ),
        "needs_action" => matches!(token, "project_already_open" | "save_required" | "other"),
        "readback" => token == "empty_nodes",
        "job" => matches!(token, "abandoned" | "other"),
        "redeem" => matches!(token, "budget_timeout" | "prepare_timeout"),
        "cdn" => matches!(token, "budget_timeout" | "network"),
        "link" => matches!(
            token,
            "invalid" | "declined" | "confirmation_required" | "unavailable"
        ),
        _ => false,
    }
}

fn stage(value: &str) -> &str {
    match value {
        "submit" | "precheck" | "launching_host" | "awaiting_account" | "preparing"
        | "downloading" | "importing" | "readback" => value,
        "awaiting_resolution" => "importing",
        _ => "unknown",
    }
}

// Custom build labels can contain names. Only report numbered releases.
fn release_version(version: &str) -> Option<String> {
    adapter_version(version).filter(|v| !v.contains(['-', '+']))
}

enum Observation {
    Received(SystemTime, Option<u64>),
    Terminal(Option<u64>),
}

fn count(
    source: &str,
    dcc: &str,
    stage_name: &str,
    reason: &str,
    raw: &str,
    version: &str,
    observation: Observation,
) {
    let dcc = host_type(dcc);
    let (outcome, at, ms) = match observation {
        Observation::Received(at, ms) => (
            if reason.is_empty() {
                "accepted"
            } else {
                "rejected"
            },
            at,
            ms,
        ),
        Observation::Terminal(ms) => {
            let outcome = match reason {
                "" => "ok",
                "cancelled" => "cancelled",
                _ => "error",
            };
            (outcome, SystemTime::now(), ms)
        }
    };
    let reason = if reason.is_empty() || REASONS.contains(&reason) {
        reason
    } else {
        "internal_error"
    };
    let stage = if reason.is_empty() {
        ""
    } else if reason == "readback_empty" {
        "readback"
    } else {
        stage(stage_name)
    };
    let raw = match raw {
        value if valid_raw(value) => value,
        value if value.starts_with("adapter:") => "adapter:other",
        value if value.starts_with("exc:") => "exc:other",
        value if value.starts_with("needs_action:") => "needs_action:other",
        _ => "",
    };
    let version = release_version(version).unwrap_or_default();
    sample_at(
        &format!("import|{source}|{dcc}|{outcome}|{stage}|{reason}|{raw}|{version}"),
        ms,
        at,
    );
}

/// Count a link that never reached the gateway's import service.
fn link_refusal(dcc: &str, reason: &str) {
    let (code, raw) = match reason {
        "import_declined" => ("cancelled", "link:declined"),
        "confirmation_required" => ("invalid_link", "link:confirmation_required"),
        "unavailable" => ("internal_error", "link:unavailable"),
        _ => ("invalid_link", "link:invalid"),
    };
    count(
        "link",
        dcc,
        "precheck",
        code,
        raw,
        "",
        Observation::Terminal(None),
    );
}

pub(crate) fn refused(dcc: &str, code: &str, received_at: SystemTime) {
    let stage = if matches!(
        code,
        "host_not_allowed" | "origin_not_allowed" | "payload_too_large"
    ) {
        "precheck"
    } else {
        "submit"
    };
    count(
        "webapp",
        dcc,
        stage,
        code,
        "",
        "",
        Observation::Received(received_at, None),
    );
}

pub(crate) fn local(event: ImportEvent<'_>) {
    let source = match event {
        ImportEvent::Accepted { ticket: false, .. }
        | ImportEvent::Finished { ticket: false, .. }
        | ImportEvent::Refused { ticket: false, .. } => "admin_ui",
        _ => "link",
    };
    observe(source, event);
}

pub(crate) fn website(event: ImportEvent<'_>) {
    observe("webapp", event);
}

fn observe(source: &str, event: ImportEvent<'_>) {
    let (dcc, stage, code, facts, details, observation) = match event {
        ImportEvent::Accepted {
            dcc, received_at, ..
        } => {
            return count(
                source,
                dcc,
                "",
                "",
                "",
                "",
                Observation::Received(received_at, None),
            );
        }
        ImportEvent::LinkRefused { dcc, reason } => return link_refusal(dcc, reason),
        ImportEvent::Dismissed { dcc } => return link_refusal(dcc, "import_declined"),
        ImportEvent::Refused {
            received_at,
            dcc,
            code,
            diagnostics,
            elapsed_ms,
            ..
        } => (
            dcc,
            "submit",
            code,
            diagnostics,
            None,
            Observation::Received(received_at, Some(elapsed_ms)),
        ),
        ImportEvent::Finished {
            dcc,
            stage,
            code,
            diagnostics,
            details,
            elapsed_ms,
            ..
        } => (
            dcc,
            stage,
            code.unwrap_or_default(),
            diagnostics,
            details,
            Observation::Terminal(Some(elapsed_ms)),
        ),
    };
    let diagnosis = diagnose(code, stage, details, facts);
    let version = facts
        .and_then(|d| d.adapter_version.as_deref())
        .unwrap_or_default();
    count(
        source,
        dcc,
        stage,
        diagnosis.code.map_or(code, |(replacement, _)| replacement),
        diagnosis.raw_error.as_deref().unwrap_or_default(),
        version,
        observation,
    );
}

pub(crate) fn rows(counters: &Counters) -> Vec<(&'static str, Value)> {
    sample_rows(
        counters,
        "import|",
        "meshy_dcc_webapp_imports",
        200,
        |parts| {
            let [
                source @ ("webapp" | "link" | "admin_ui"),
                dcc,
                outcome @ ("accepted" | "rejected" | "ok" | "error" | "cancelled"),
                step,
                reason,
                raw,
                version,
            ] = *parts
            else {
                return None;
            };
            if (!reason.is_empty() && !REASONS.contains(&reason))
                || (!raw.is_empty() && !valid_raw(raw))
            {
                return None;
            }
            Some(json!({
                "phase": if matches!(outcome,"accepted"|"rejected") { "received" } else { "terminal" },
                "source": source,
                "dcc_type": host_type(dcc),
                "outcome": outcome,
                "fail_stage": (!step.is_empty()).then(|| stage(step)),
                "fail_reason": (!reason.is_empty()).then_some(reason),
                "raw_error": (!raw.is_empty()).then_some(raw),
                "adapter_version": release_version(version),
            }))
        },
    )
}
