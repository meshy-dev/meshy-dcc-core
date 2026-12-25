//! Structured import diagnostics on `/webapp/v1`: `details.raw_error` and
//! `details.exception_type` of a failed job, the target's versions, an empty
//! import reported as `readback_empty`, and nothing free-form in any of them.

use serde_json::{Value, json};

use meshy_dcc_gateway::import::ImportDiagnostics;
use meshy_dcc_gateway::import::testing::{MockAnswer, ticket};

use super::api_tests::{BLENDER_ID, Site};
use super::diagnostics::{MAX_RAW_ERROR_LEN, adapter_version, diagnose, host_version};

/// What the fixture's Blender connector puts in a failed answer: the user's
/// name, a local path and a scene name.
const PRIVATE: [&str; 5] = ["alice", "/Users", "Secret", "hero.fbx", "Errno"];

/// A connector `answer`, as a job's diagnostics hold it.
fn answered(answer: Value) -> ImportDiagnostics {
    ImportDiagnostics {
        tool_result: Some(
            json!({
                "content": [{"type": "text", "text": answer.to_string()}],
                "isError": false
            })
            .into(),
        ),
        ..ImportDiagnostics::default()
    }
}

fn caused(cause: &'static str) -> ImportDiagnostics {
    ImportDiagnostics {
        cause: Some(cause),
        ..ImportDiagnostics::default()
    }
}

/// `raw_error` of a job that failed with `code` in `stage`.
fn raw(
    code: &str,
    stage: &str,
    details: Option<&Value>,
    diagnostics: &ImportDiagnostics,
) -> String {
    diagnose(code, stage, details, Some(diagnostics))
        .raw_error
        .unwrap_or_default()
}

#[test]
fn a_connector_answer_gives_its_code_then_its_exception() {
    let coded = answered(json!({
        "success": false, "error": "copy_failed", "message": "copy failed: /Users/alice/x.fbx",
        "_meta": {"dcc.error": {"type": "OSError", "message": "/Users/alice"}}
    }));
    let diagnosis = diagnose("import_failed", "importing", None, Some(&coded));
    assert_eq!(diagnosis.raw_error.as_deref(), Some("adapter:copy_failed"));
    assert_eq!(diagnosis.exception_type.as_deref(), Some("OSError"));
    assert_eq!(diagnosis.code, None);

    // `skill_exception`: the class name is the error.
    let crashed = answered(json!({
        "success": false, "error": "RuntimeError", "context": {"error_type": "RuntimeError"}
    }));
    let diagnosis = diagnose("import_failed", "importing", None, Some(&crashed));
    assert_eq!(diagnosis.raw_error.as_deref(), Some("exc:RuntimeError"));
    assert_eq!(diagnosis.exception_type.as_deref(), Some("RuntimeError"));

    // A sentence where the code belongs is not passed on.
    let prose = answered(json!({
        "success": false, "error": "bpy could not be imported from /Users/alice"
    }));
    assert_eq!(
        raw("import_failed", "importing", None, &prose),
        "adapter:other"
    );
    let long = answered(json!({"success": false, "error": "a".repeat(49)}));
    assert_eq!(
        raw("import_failed", "importing", None, &long),
        "adapter:other"
    );
    let class_with_path = answered(json!({
        "success": false, "_meta": {"dcc.error": {"type": "Error at /Users/alice"}}
    }));
    assert_eq!(
        raw("import_failed", "importing", None, &class_with_path),
        "adapter:other"
    );

    // A question nobody can answer, and no result at all.
    let asked = answered(json!({"success": false, "context": {
        "success": false, "imported_nodes": [],
        "extra": {"needs_action": {"code": "project_already_open", "message": "open"}}
    }}));
    assert_eq!(
        raw("project_already_open", "importing", None, &asked),
        "needs_action:project_already_open"
    );
    assert_eq!(
        raw(
            "import_failed",
            "importing",
            None,
            &answered(json!({"status": "done"}))
        ),
        "adapter:empty_envelope"
    );

    // A gateway call's answer (`slug` and `output`).
    let gateway = ImportDiagnostics {
        tool_result: Some(
            json!({"slug": "s", "output": {"success": false, "error": "merge_failed"}}).into(),
        ),
        ..ImportDiagnostics::default()
    };
    assert_eq!(
        raw("import_failed", "importing", None, &gateway),
        "adapter:merge_failed"
    );
}

#[test]
fn an_empty_import_is_readback_empty() {
    let nothing = answered(json!({"success": false, "error": "nothing_imported"}));
    let diagnosis = diagnose("import_failed", "importing", None, Some(&nothing));
    assert_eq!(diagnosis.code.map(|(code, _)| code), Some("readback_empty"));
    assert_eq!(
        diagnosis.raw_error.as_deref(),
        Some("adapter:nothing_imported")
    );
    // The code only counts on an import that failed with it.
    let diagnosis = diagnose("outcome_unknown", "importing", None, Some(&nothing));
    assert_eq!(diagnosis.code, None);

    let blank = answered(json!({"success": true, "imported_nodes": []}));
    let diagnosis = diagnose("readback_empty", "importing", None, Some(&blank));
    assert_eq!(diagnosis.code, None);
    assert_eq!(diagnosis.raw_error.as_deref(), Some("readback:empty_nodes"));
}

#[test]
fn service_failures_come_from_fixed_lists() {
    let refused = ImportDiagnostics {
        service_error: Some("skill-not-loaded".into()),
        ..ImportDiagnostics::default()
    };
    assert_eq!(
        raw("import_failed", "importing", None, &refused),
        "svc:skill-not-loaded"
    );
    let unknown = ImportDiagnostics {
        service_error: Some("C:\\Users\\alice".into()),
        ..ImportDiagnostics::default()
    };
    assert_eq!(
        raw("outcome_unknown", "importing", None, &unknown),
        "svc:other"
    );

    for (cause, stage, expected) in [
        ("launch_error", "launching_host", "launch:start_error"),
        ("launch_timeout", "launching_host", "launch:start_timeout"),
        ("launch_not_ready", "launching_host", "launch:start_failed"),
        ("no_instance_id", "launching_host", "launch:no_instance_id"),
        (
            "invalid_instance_id",
            "launching_host",
            "launch:invalid_instance_id",
        ),
        (
            "registration_timeout",
            "launching_host",
            "launch:register_timeout",
        ),
        (
            "launch_plan_missing",
            "launching_host",
            "launch:launch_plan_missing",
        ),
        (
            "missing_executable",
            "launching_host",
            "launch:missing_executable",
        ),
        (
            "instance_closed",
            "launching_host",
            "host:closed_before_declare",
        ),
        (
            "instance_closed",
            "awaiting_account",
            "host:closed_during_account_wait",
        ),
        ("instance_closed", "importing", "host:not_live"),
        ("skill_load_timeout", "importing", "host:skill_load_timeout"),
        ("prepare_timeout", "preparing", "redeem:prepare_timeout"),
        ("download_error", "downloading", "cdn:network"),
        ("abandoned", "downloading", "job:abandoned"),
        ("something_new", "downloading", "job:other"),
    ] {
        assert_eq!(raw("x", stage, None, &caused(cause)), expected, "{cause}");
    }
    let redeem = json!({"stage": "redeem"});
    let fetch = json!({"stage": "fetch"});
    let timeout = caused("download_timeout");
    assert_eq!(
        raw("download_failed", "downloading", Some(&redeem), &timeout),
        "redeem:budget_timeout"
    );
    assert_eq!(
        raw("download_failed", "downloading", Some(&fetch), &timeout),
        "cdn:budget_timeout"
    );

    let cdn = |status| ImportDiagnostics {
        http_status: Some(status),
        ..ImportDiagnostics::default()
    };
    assert_eq!(
        raw("download_failed", "downloading", None, &cdn(503)),
        "cdn_http:503"
    );
    assert_eq!(raw("download_failed", "downloading", None, &cdn(42)), "");
    assert_eq!(
        diagnose("cancelled", "preparing", None, None),
        Default::default()
    );
}

#[test]
fn every_raw_error_is_short_plain_ascii() {
    let class = format!("E{}", "x".repeat(47));
    let code = format!("c{}", "x".repeat(47));
    for diagnostics in [
        answered(json!({"success": false, "error": code})),
        answered(json!({"success": false, "error": class})),
        answered(json!({"success": false, "context": {"success": false,
            "extra": {"needs_action": {"code": code}}}})),
    ] {
        let raw = raw("import_failed", "importing", None, &diagnostics);
        assert!(!raw.is_empty() && raw.len() <= MAX_RAW_ERROR_LEN, "{raw}");
        assert!(
            raw.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-')),
            "{raw}"
        );
    }
}

#[test]
fn versions_are_numbers() {
    assert_eq!(host_version("4.5.1").as_deref(), Some("4.5.1"));
    assert_eq!(host_version("6000.0.23f1").as_deref(), Some("6000.0.23"));
    assert_eq!(host_version("2025").as_deref(), Some("2025"));
    assert_eq!(host_version("1.2.3.4.5").as_deref(), Some("1.2.3.4"));
    assert_eq!(host_version("alice's build"), None);
    assert_eq!(host_version(""), None);

    assert_eq!(adapter_version("0.1.6").as_deref(), Some("0.1.6"));
    assert_eq!(adapter_version("0.2.0-rc.1").as_deref(), Some("0.2.0-rc.1"));
    assert_eq!(adapter_version("0.2.0+dev").as_deref(), Some("0.2.0+dev"));
    assert_eq!(adapter_version("dev"), None);
    assert_eq!(adapter_version("0.1.0 /Users/alice"), None);
    assert_eq!(adapter_version("0.1.0-a_very_long_suffix_here"), None);
}

/// Import `name` into the fixture's Blender and return the ended job.
async fn imported(site: &Site, n: u32, name: &str) -> Value {
    site.redeemer.answer(
        &ticket(n),
        MockAnswer::Asset {
            url: site.fx.cdn_url("/bundle.zip"),
            format: "fbx".into(),
            animation: false,
        },
    );
    let job_id = site.blender(n, name).await;
    site.ended(&job_id).await
}

/// `job` holds none of [`PRIVATE`] outside its `message`, which the website
/// shows and never reports.
#[track_caller]
fn assert_private(job: &Value) {
    let mut shown = job.clone();
    shown.as_object_mut().unwrap().remove("message");
    let shown = shown.to_string();
    for private in PRIVATE {
        assert!(!shown.contains(private), "{private} in {shown}");
    }
}

/// The fixture's Blender connector fails each import as connectors do; the
/// job carries the code, the exception's class and the versions, and
/// nothing the connector said.
#[tokio::test]
async fn a_failed_import_says_why_without_what_the_connector_said() {
    let site = Site::start().await;

    let ok = imported(&site, 1, "Hero").await;
    assert_eq!(ok["status"], "ok", "{ok}");
    assert_eq!(ok["host_version"], "1.0", "{ok}");
    assert_eq!(ok["adapter_version"], "0.1.0", "{ok}");
    assert!(ok.get("details").is_none(), "{ok}");

    for (n, name, code, details) in [
        (
            2,
            "Empty",
            "readback_empty",
            json!({"raw_error": "adapter:nothing_imported"}),
        ),
        (
            3,
            "Blank",
            "readback_empty",
            json!({"raw_error": "readback:empty_nodes"}),
        ),
        (
            4,
            "Crash",
            "import_failed",
            json!({"raw_error": "exc:PermissionError", "exception_type": "PermissionError"}),
        ),
        (
            5,
            "Coded",
            "import_failed",
            json!({"raw_error": "adapter:import_failed", "exception_type": "RuntimeError"}),
        ),
        (
            6,
            "Prose",
            "import_failed",
            json!({"raw_error": "adapter:other"}),
        ),
        (
            7,
            "Silent",
            "import_failed",
            json!({"raw_error": "adapter:empty_envelope"}),
        ),
    ] {
        let job = imported(&site, n, name).await;
        assert_eq!(job["status"], "error", "{name}: {job}");
        assert_eq!(job["stage"], "importing", "{name}: {job}");
        assert_eq!(job["code"], code, "{name}: {job}");
        assert_eq!(job["details"], details, "{name}: {job}");
        assert_eq!(job["retryable"], false, "{name}: {job}");
        assert_eq!(job["legacy_fallback"], false, "{name}: {job}");
        assert_eq!(job["instance_id"], BLENDER_ID, "{name}: {job}");
        assert_eq!(job["format"], "fbx", "{name}: {job}");
        assert_eq!(job["host_version"], "1.0", "{name}: {job}");
        assert_eq!(job["adapter_version"], "0.1.0", "{name}: {job}");
        assert!(job.get("readback").is_none(), "{name}: {job}");
        assert_private(&job);
    }
    // The empty import's message is Core's own.
    let job = imported(&site, 8, "Empty").await;
    assert!(!job["message"].as_str().unwrap().contains("alice"), "{job}");
}

/// A download the CDN refused names its HTTP status.
#[tokio::test]
async fn a_refused_download_names_its_status() {
    let site = Site::start().await;
    site.redeemer.answer(
        &ticket(1),
        MockAnswer::Asset {
            url: site.fx.cdn_url("/forbidden.glb"),
            format: "glb".into(),
            animation: false,
        },
    );
    let job_id = site.blender(1, "Hero").await;
    let job = site.ended(&job_id).await;
    assert_eq!(job["stage"], "downloading", "{job}");
    assert_eq!(job["details"]["stage"], "fetch", "{job}");
    assert_eq!(job["details"]["raw_error"], "cdn_http:403", "{job}");
    assert_eq!(job["host_version"], "1.0", "{job}");
}
