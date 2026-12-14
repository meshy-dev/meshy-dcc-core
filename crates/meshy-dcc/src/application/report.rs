//! `meshy-dcc report`: a bug report built from public-safe local facts, shown
//! to the user first, and sent to the Meshy intake only when they say yes.
//!
//! Shared assembly, redaction, preview, and intake submission live in
//! `meshy_dcc_ops::report`; this module wires the CLI's `doctor` snapshot and
//! running-gateway findings query into it.

use std::time::Duration;

use serde_json::Value;

use crate::application::control_plane::DccControlPlane;
use crate::application::doctor::{DoctorContext, run_doctor};
use crate::application::gateway_ensure;
use crate::domain::rest::FeedbackQueryRequest;

pub use meshy_dcc_ops::report::{
    MAX_SUMMARY_CHARS, REPORT_INTAKE_URL, REPORT_SCHEMA, REPORT_URL_ENV, build_payload,
    did_not_send, intake_url, preview, project_finding, project_findings, send, send_command,
    validate_summary,
};

const FINDINGS_TIMEOUT: Duration = Duration::from_secs(5);

/// Gather the local facts and build the exact payload that `send` would post.
pub async fn collect(
    summary: &str,
    source: &str,
    control: &DccControlPlane,
    doctor: &DoctorContext,
) -> anyhow::Result<Value> {
    let environment = environment(doctor).await?;
    build_payload(summary, source, environment, recent_findings(control).await)
}

/// The public projection of `doctor`, plus the installed connectors and live
/// hosts that doctor only counts.
async fn environment(doctor: &DoctorContext) -> anyhow::Result<Value> {
    let snapshot = run_doctor(doctor.request(None, None, None)).await?;
    let registry_dir = gateway_ensure::default_registry_dir().ok();
    Ok(meshy_dcc_ops::report::sanitize_environment(
        snapshot,
        registry_dir,
    ))
}

/// Finding v1 rows of the last 24 hours from a gateway that is already up;
/// none when it is not. Asking never starts one.
async fn recent_findings(control: &DccControlPlane) -> Vec<Value> {
    let request = FeedbackQueryRequest {
        range: "24h".into(),
        dcc_type: None,
        severity: None,
        // Headroom for legacy rows, which are skipped.
        limit: 100,
    };
    let Ok(Ok(listing)) =
        tokio::time::timeout(FINDINGS_TIMEOUT, control.feedback_entries(request)).await
    else {
        return Vec::new();
    };
    let rows = listing["entries"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    project_findings(rows)
}
