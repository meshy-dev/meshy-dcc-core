//! Error codes for failed calls to Meshy's cloud.
//!
//! They keep exit code 1, which every cloud error had before it got a code of
//! its own, so none of them shares a name with a code of another exit status.

use meshy_dcc_cloud::{CloudError, TOOL_ERROR_CODE};
use serde_json::json;

use super::output::{ErrorEnvelope, ExitCode};

/// What the caller can do about a failed cloud call.
struct CloudFailure {
    code: &'static str,
    /// `details.reason`.
    reason: &'static str,
    retryable: bool,
}

const fn failure(code: &'static str, reason: &'static str) -> CloudFailure {
    CloudFailure {
        code,
        reason,
        retryable: false,
    }
}

const NOT_SIGNED_IN: CloudFailure = failure("NOT_SIGNED_IN", "not_signed_in");
const MISSING_PERMISSION: CloudFailure = failure("ACCESS_DENIED", "missing_permission");
const TASK_NOT_FOUND: CloudFailure = failure("TASK_NOT_FOUND", "task_not_found");
const PLAN_OR_CREDITS: CloudFailure = failure("PLAN_OR_CREDITS", "plan_or_credits");
const RATE_LIMITED: CloudFailure = CloudFailure {
    retryable: true,
    ..failure("RATE_LIMITED", "rate_limited")
};
const MESHY_UNAVAILABLE: CloudFailure = CloudFailure {
    retryable: true,
    ..failure("MESHY_UNAVAILABLE", "cloud_unavailable")
};

/// The envelope of `error` with `message`, or `None` for one without a code
/// of its own.
pub(crate) fn cloud_error_envelope(error: &CloudError, message: &str) -> Option<ErrorEnvelope> {
    let CloudFailure {
        code,
        reason,
        retryable,
    } = classify(error)?;
    let mut details = json!({"reason": reason});
    if matches!(error, CloudError::HttpStatus { status: 401, .. }) {
        details["hint"] = json!(
            "Sign in with `meshy-dcc auth login`. If MESHY_API_KEY is set, check that key: it is \
             used before the sign-in."
        );
    }
    Some(
        ErrorEnvelope::new(code, message, ExitCode::GeneralError)
            .with_retryable(retryable)
            .with_details(details),
    )
}

fn classify(error: &CloudError) -> Option<CloudFailure> {
    Some(match error {
        CloudError::NotSignedIn | CloudError::MissingRefreshToken => NOT_SIGNED_IN,
        CloudError::ReauthRequired => failure("NOT_SIGNED_IN", "reauth_required"),
        // Meshy refused to renew the sign-in: it expired or was revoked.
        CloudError::OAuthProtocol { error, .. } if error == "invalid_grant" => {
            failure("NOT_SIGNED_IN", "reauth_required")
        }
        CloudError::HttpStatus {
            status, message, ..
        } => match status {
            401 => NOT_SIGNED_IN,
            402 => PLAN_OR_CREDITS,
            403 if message.contains("insufficient_scope") => MISSING_PERMISSION,
            // An API key can also be refused for where it is used from or for
            // its type; the message says which.
            403 => failure("ACCESS_DENIED", "access_denied"),
            429 => RATE_LIMITED,
            503 => MESHY_UNAVAILABLE,
            // Meshy may have done part of the call.
            500..=599 => failure("MESHY_UNAVAILABLE", "cloud_unavailable"),
            _ => return None,
        },
        // Only a request that never reached Meshy is safe to repeat: a
        // download may have been counted against the plan's limit.
        CloudError::Http(err) => CloudFailure {
            retryable: err.is_connect(),
            ..failure("MESHY_UNAVAILABLE", "cloud_unreachable")
        },
        CloudError::McpRpc { code, message } if *code == TOOL_ERROR_CODE => {
            return classify_tool_error(error, message);
        }
        _ => return None,
    })
}

/// A tool's error carries only a text, so the ones a user can act on are told
/// apart by it.
fn classify_tool_error(error: &CloudError, message: &str) -> Option<CloudFailure> {
    let starts = |prefixes: &[&str]| prefixes.iter().any(|text| message.starts_with(text));
    Some(if error.is_task_not_found() {
        TASK_NOT_FOUND
    } else if starts(&["scope_not_granted"]) {
        MISSING_PERMISSION
    } else if message.contains("account is banned") {
        failure("ACCESS_DENIED", "account_blocked")
    } else if starts(&[
        "Please upgrade",
        "You have reached your download limit",
        "Not enough Meshy credits",
    ]) {
        PLAN_OR_CREDITS
    } else if starts(&["Too many requests", "Another download is in progress"]) {
        RATE_LIMITED
    } else if message.contains("temporarily unavailable") {
        MESHY_UNAVAILABLE
    } else {
        return None;
    })
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;
    use crate::presentation::output::error_envelope;

    fn status(status: u16) -> CloudError {
        status_saying(status, "answer")
    }

    fn status_saying(status: u16, message: &str) -> CloudError {
        CloudError::HttpStatus {
            endpoint: "https://mcp.meshy.ai/mcp".to_string(),
            status,
            message: message.to_string(),
            retry_after: None,
        }
    }

    fn tool(message: &str) -> CloudError {
        CloudError::McpRpc {
            code: TOOL_ERROR_CODE,
            message: message.to_string(),
        }
    }

    #[test]
    fn cloud_errors_have_codes_and_keep_exit_code_1() {
        for (error, code, reason, retryable) in [
            (
                CloudError::NotSignedIn,
                "NOT_SIGNED_IN",
                "not_signed_in",
                false,
            ),
            (
                CloudError::MissingRefreshToken,
                "NOT_SIGNED_IN",
                "not_signed_in",
                false,
            ),
            (
                CloudError::ReauthRequired,
                "NOT_SIGNED_IN",
                "reauth_required",
                false,
            ),
            (
                CloudError::OAuthProtocol {
                    error: "invalid_grant".to_string(),
                    description: "refresh token revoked".to_string(),
                },
                "NOT_SIGNED_IN",
                "reauth_required",
                false,
            ),
            (status(401), "NOT_SIGNED_IN", "not_signed_in", false),
            (status(402), "PLAN_OR_CREDITS", "plan_or_credits", false),
            (status(403), "ACCESS_DENIED", "access_denied", false),
            (
                status_saying(403, r#"{"error":"ip_not_authorized"}"#),
                "ACCESS_DENIED",
                "access_denied",
                false,
            ),
            (
                status_saying(403, r#"{"error":"insufficient_scope"}"#),
                "ACCESS_DENIED",
                "missing_permission",
                false,
            ),
            (status(429), "RATE_LIMITED", "rate_limited", true),
            (status(503), "MESHY_UNAVAILABLE", "cloud_unavailable", true),
            (status(504), "MESHY_UNAVAILABLE", "cloud_unavailable", false),
            (
                tool("Task not found."),
                "TASK_NOT_FOUND",
                "task_not_found",
                false,
            ),
            (
                tool("scope_not_granted: this API key lacks the permissions list_tasks needs"),
                "ACCESS_DENIED",
                "missing_permission",
                false,
            ),
            (
                tool("this Meshy account is banned"),
                "ACCESS_DENIED",
                "account_blocked",
                false,
            ),
            (
                tool("Please upgrade plan to download models"),
                "PLAN_OR_CREDITS",
                "plan_or_credits",
                false,
            ),
            (
                tool("You have reached your download limit"),
                "PLAN_OR_CREDITS",
                "plan_or_credits",
                false,
            ),
            (
                tool("Not enough Meshy credits for this generation."),
                "PLAN_OR_CREDITS",
                "plan_or_credits",
                false,
            ),
            (
                tool("Too many requests. Try again in a moment."),
                "RATE_LIMITED",
                "rate_limited",
                true,
            ),
            (
                tool("Another download is in progress, please retry"),
                "RATE_LIMITED",
                "rate_limited",
                true,
            ),
            (
                tool("the Meshy service is temporarily unavailable; try again shortly"),
                "MESHY_UNAVAILABLE",
                "cloud_unavailable",
                true,
            ),
        ] {
            let text = error.to_string();
            // Commands wrap the error in what they were doing.
            let wrapped = Err::<(), _>(error).context("listing").unwrap_err();
            let envelope = error_envelope(&wrapped).error;
            assert_eq!(envelope.code, code, "{text}");
            assert_eq!(envelope.exit_code, 1, "{text}");
            assert_eq!(envelope.retryable, retryable, "{text}");
            assert_eq!(envelope.message, format!("listing: {text}"));
            assert_eq!(envelope.details.unwrap()["reason"], reason, "{text}");
        }
    }

    #[test]
    fn a_refused_credential_says_how_to_sign_in() {
        let details = error_envelope(&status(401).into()).error.details.unwrap();
        assert!(
            details["hint"]
                .as_str()
                .unwrap()
                .contains("meshy-dcc auth login")
        );
    }

    #[test]
    fn other_cloud_errors_stay_general() {
        for error in [
            CloudError::StateMismatch,
            status(400),
            tool("this task has no download in that format; use one of the formats get_task lists"),
            // The text of a tool error only counts in a tool error.
            CloudError::McpRpc {
                code: -32602,
                message: "Task not found.".to_string(),
            },
        ] {
            let envelope = error_envelope(&error.into()).error;
            assert_eq!(envelope.code, "GENERAL_ERROR");
            assert_eq!(envelope.exit_code, 1);
            assert_eq!(envelope.details, None);
        }
    }

    #[tokio::test]
    async fn an_unreachable_meshy_can_be_tried_again() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let refused = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://127.0.0.1:{port}/mcp"))
            .send()
            .await
            .unwrap_err();
        let envelope = error_envelope(&CloudError::Http(refused).into()).error;
        assert_eq!(envelope.code, "MESHY_UNAVAILABLE");
        assert_eq!(envelope.exit_code, 1);
        assert!(envelope.retryable);
        assert_eq!(envelope.details.unwrap()["reason"], "cloud_unreachable");
    }

    /// Meshy may have got the request, so it is not one to repeat blindly.
    #[tokio::test]
    async fn a_request_without_an_answer_is_not_retryable() {
        // Accepts connections and never answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let timed_out = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_millis(200))
            .build()
            .unwrap()
            .get(format!("http://{}/mcp", listener.local_addr().unwrap()))
            .send()
            .await
            .unwrap_err();
        assert!(timed_out.is_timeout(), "{timed_out:?}");
        let envelope = error_envelope(&CloudError::Http(timed_out).into()).error;
        assert_eq!(envelope.code, "MESHY_UNAVAILABLE");
        assert_eq!(envelope.exit_code, 1);
        assert!(!envelope.retryable);
        assert_eq!(envelope.details.unwrap()["reason"], "cloud_unreachable");
    }
}
