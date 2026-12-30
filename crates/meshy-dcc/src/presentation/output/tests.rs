use super::*;

#[test]
fn failed_call_envelope_preserves_structured_tool_diagnostics() {
    let value = serde_json::json!({
        "success": false,
        "result": {
            "isError": true,
            "structuredContent": {
                "success": false,
                "message": "Failed to inspect Blueprint 'BP_ShooterEnemyAI'",
                "error": "RuntimeError",
                "context": {
                    "reason": "internal_error",
                    "error_type": "RuntimeError",
                    "traceback": "RuntimeError: large graph reflection failed"
                },
                "_meta": {
                    "dcc.error": {
                        "type": "RuntimeError",
                        "message": "large graph reflection failed"
                    }
                }
            }
        }
    });

    let envelope = failure_envelope(&value, ExitCode::GeneralError);

    assert_eq!(
        envelope.error.message,
        "Failed to inspect Blueprint 'BP_ShooterEnemyAI'"
    );
    let details = envelope.error.details.expect("structured failure details");
    assert_eq!(details["reason"], "internal_error");
    assert_eq!(details["error_type"], "RuntimeError");
    assert_eq!(
        details["traceback"],
        "RuntimeError: large graph reflection failed"
    );
}
use serde_json::json;

#[test]
fn output_format_parsing() {
    assert_eq!(
        OutputFormat::from_flag("human").unwrap(),
        OutputFormat::Human
    );
    assert_eq!(
        OutputFormat::from_flag("pretty").unwrap(),
        OutputFormat::Human
    );
    assert_eq!(OutputFormat::from_flag("json").unwrap(), OutputFormat::Json);
    assert_eq!(
        OutputFormat::from_flag("ndjson").unwrap(),
        OutputFormat::Ndjson
    );
    assert_eq!(OutputFormat::from_flag("toon").unwrap(), OutputFormat::Toon);
    assert!(OutputFormat::from_flag("xml").is_err());
    assert!(OutputFormat::from_flag("").is_err());
}

#[test]
fn output_format_case_insensitive() {
    assert_eq!(OutputFormat::from_flag("JSON").unwrap(), OutputFormat::Json);
    assert_eq!(
        OutputFormat::from_flag("NdJson").unwrap(),
        OutputFormat::Ndjson
    );
    assert_eq!(
        OutputFormat::from_flag("HUMAN").unwrap(),
        OutputFormat::Human
    );
    assert_eq!(OutputFormat::from_flag("TOON").unwrap(), OutputFormat::Toon);
}

#[test]
fn toon_output_round_trips() {
    let expected = json!({
        "total": 2,
        "instances": [
            {"dcc_type": "unreal", "scene": "DemoMap"},
            {"dcc_type": "maya", "scene": "shot_010"},
        ],
    });

    let encoded = serialize_value(OutputFormat::Toon, &expected).unwrap();
    let decoded: serde_json::Value = toon_format::decode_default(&encoded).unwrap();

    assert_eq!(decoded, expected);
}

#[test]
fn exit_code_values() {
    assert_eq!(ExitCode::Success.as_i32(), 0);
    assert_eq!(ExitCode::GeneralError.as_i32(), 1);
    assert_eq!(ExitCode::InvalidInput.as_i32(), 2);
    assert_eq!(ExitCode::Unavailable.as_i32(), 3);
    assert_eq!(ExitCode::Timeout.as_i32(), 4);
    assert_eq!(ExitCode::Cancelled.as_i32(), 5);
    assert_eq!(ExitCode::PermissionDenied.as_i32(), 6);
    assert_eq!(ExitCode::Conflict.as_i32(), 7);
}

#[test]
fn exit_code_from_http_status() {
    assert_eq!(ExitCode::from_http_status(200), ExitCode::Success);
    assert_eq!(ExitCode::from_http_status(201), ExitCode::Success);
    assert_eq!(ExitCode::from_http_status(400), ExitCode::InvalidInput);
    assert_eq!(ExitCode::from_http_status(401), ExitCode::PermissionDenied);
    assert_eq!(ExitCode::from_http_status(403), ExitCode::PermissionDenied);
    assert_eq!(ExitCode::from_http_status(404), ExitCode::InvalidInput);
    assert_eq!(ExitCode::from_http_status(408), ExitCode::Timeout);
    assert_eq!(ExitCode::from_http_status(409), ExitCode::Conflict);
    assert_eq!(ExitCode::from_http_status(429), ExitCode::Unavailable);
    assert_eq!(ExitCode::from_http_status(500), ExitCode::Unavailable);
    assert_eq!(ExitCode::from_http_status(503), ExitCode::Unavailable);
    assert_eq!(ExitCode::from_http_status(418), ExitCode::GeneralError);
}

#[test]
fn error_envelope_serialization() {
    let env = ErrorEnvelope::new(
        "TIMEOUT",
        "operation timed out after 30s",
        ExitCode::Timeout,
    )
    .with_retryable(true);
    let json = serde_json::to_string(&env).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["error"]["code"], "TIMEOUT");
    assert_eq!(parsed["error"]["message"], "operation timed out after 30s");
    assert_eq!(parsed["error"]["exit_code"], 4);
    assert_eq!(parsed["error"]["retryable"], true);
    assert!(parsed["error"]["details"].is_null());
}

#[test]
fn failed_job_envelope_reads_the_waited_result() {
    let value = json!({
        "isError": false,
        "structuredContent": {
            "status": "completed",
            "error": null,
            "result": {
                "success": false,
                "message": "Unity refresh and compile job state returned: failed.",
                "error": "Unity script compilation failed; inspect the Unity Console."
            }
        }
    });
    let envelope = failure_envelope(&value, ExitCode::GeneralError);
    assert_eq!(
        envelope.error.message,
        "Unity refresh and compile job state returned: failed."
    );
    let details = envelope.error.details.expect("details");
    assert_eq!(
        details["error"],
        "Unity script compilation failed; inspect the Unity Console."
    );
}

#[test]
fn gateway_error_body_supplies_message_and_reason() {
    let error = anyhow::Error::new(crate::infra::http::HttpError::Status {
        status: reqwest::StatusCode::CONFLICT,
        body: json!({"error": {"kind": "skill-not-loaded", "message": "skill 'x' is not loaded"}})
            .to_string(),
    });
    let env = serde_json::to_value(error_envelope(&error)).unwrap();
    assert_eq!(env["error"]["code"], "CONFLICT");
    assert_eq!(env["error"]["message"], "skill 'x' is not loaded");
    assert_eq!(env["error"]["details"]["reason"], "skill_not_loaded");
    assert_eq!(env["error"]["details"]["http_status"], 409);
}

#[test]
fn error_envelope_with_details() {
    let env = ErrorEnvelope::new(
        "INVALID_INPUT",
        "missing required field",
        ExitCode::InvalidInput,
    )
    .with_details(json!({"field": "dcc_type", "command": "call"}));
    let json = serde_json::to_string(&env).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["error"]["details"]["field"], "dcc_type");
}

#[test]
fn is_list_payload_detection() {
    let list = json!({"instances": [], "gateway": {"current": null}});
    assert!(is_list_payload(&list));
    let not_list = json!({"ok": true});
    assert!(!is_list_payload(&not_list));
}

#[test]
fn human_list_names_a_read_only_snapshot() {
    let snapshot = json!({
        "instances": [], "gateway": {"current": null}, "read_only": true,
        "read_only_reason": "failed to open registry lock: Permission denied",
    });
    let note = read_only_snapshot_note(&snapshot).expect("snapshot note");
    assert!(note.starts_with("Read-only registry snapshot"), "{note}");
    assert!(note.contains("Permission denied"), "{note}");

    let live = json!({"instances": [], "gateway": {"current": null}});
    assert_eq!(read_only_snapshot_note(&live), None);
}

/// A request to a peer that accepts the connection and never answers.
async fn timed_out_request(path: &str) -> anyhow::Error {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}{path}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    });
    let error = reqwest::Client::new()
        .post(url)
        .timeout(std::time::Duration::from_millis(200))
        .send()
        .await
        .unwrap_err();
    crate::infra::http::HttpError::Request(error).into()
}

#[tokio::test]
async fn a_timed_out_tool_call_is_unknown_not_retryable() {
    for path in ["/v1/call", "/v1/call_batch"] {
        let envelope = error_envelope(&timed_out_request(path).await);
        assert_eq!(envelope.error.code, "TIMEOUT");
        assert!(!envelope.error.retryable, "{path}");
        assert_eq!(
            envelope.error.details.as_ref().unwrap()["reason"],
            "outcome_unknown"
        );
    }
    let envelope = error_envelope(&timed_out_request("/v1/instances").await);
    assert!(
        envelope.error.retryable,
        "a read that timed out may be retried"
    );
}

fn gateway_error(status: u16, kind: &str) -> anyhow::Error {
    anyhow::Error::new(crate::infra::http::HttpError::Status {
        status: reqwest::StatusCode::from_u16(status).unwrap(),
        body: serde_json::json!({"error": {"kind": kind, "message": kind}}).to_string(),
    })
}

#[test]
fn a_call_dropped_before_it_started_is_retryable_an_unknown_one_is_not() {
    let not_applied = error_envelope(&gateway_error(503, "not-applied"));
    assert!(not_applied.error.retryable);
    assert_eq!(
        not_applied.error.details.as_ref().unwrap()["reason"],
        "not_applied"
    );
    let unknown = error_envelope(&gateway_error(504, "outcome-unknown"));
    assert!(!unknown.error.retryable);
    assert_eq!(
        unknown.error.details.as_ref().unwrap()["reason"],
        "outcome_unknown"
    );
}

#[test]
fn a_direct_call_dropped_before_it_started_is_retryable() {
    for (code, retryable) in [("NOT_APPLIED", true), ("OUTCOME_UNKNOWN", false)] {
        let value = serde_json::json!({"result": {"isError": true, "structuredContent": {
            "layer": "instance", "code": code, "message": "deadline passed",
            "details": {"reason": code.to_ascii_lowercase()},
        }}});
        let envelope = failure_envelope(&value, ExitCode::GeneralError);
        assert_eq!(envelope.error.retryable, retryable, "{code}");
        assert_eq!(
            envelope.error.details.as_ref().unwrap()["reason"],
            code.to_ascii_lowercase()
        );
    }
}

#[test]
fn apps_that_would_close_have_a_stable_code_and_no_paths() {
    use meshy_dcc_gateway_ensure::open_apps::{AppsOpen, OpenApp, RETRY_COMMAND};
    let app = |name: &str, pid| OpenApp {
        name: name.into(),
        pid,
    };
    let open = AppsOpen {
        apps: vec![app("Blender", 819), app("Maya", 900)],
        retry: RETRY_COMMAND,
    };
    let error = anyhow::Error::new(open).context("restarting");
    let envelope = serde_json::to_value(error_envelope(&error)).unwrap();
    let error = &envelope["error"];
    assert_eq!(
        (&error["code"], &error["exit_code"]),
        (&json!("CONFLICT"), &json!(7))
    );
    assert_eq!(error["retryable"], false);
    assert_eq!(
        error["details"],
        json!({"reason": "apps_open", "processes": [
            {"name": "Blender", "pid": 819}, {"name": "Maya", "pid": 900},
        ]})
    );
}
