//! Whether the program answering on a port is a Meshy DCC gateway.
//!
//! `/health` answering 200 proves only that some HTTP server is there, so both
//! probes look for what every gateway since 0.2.0 puts in its answer.

use serde_json::Value;

/// `service` in a gateway's `/health` answer.
pub const GATEWAY_SERVICE_NAME: &str = "meshy-dcc-gateway";

/// Whether `body` is a gateway's `/health` answer.
#[must_use]
pub fn is_gateway_health(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).is_ok_and(|body| body["service"] == GATEWAY_SERVICE_NAME)
}

/// Whether `body` is the `/v1/readyz` answer of a gateway that is ready.
#[must_use]
pub fn is_gateway_ready(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).is_ok_and(|body| {
        body["ok"] == true
            && body["checks"]
                .as_array()
                .is_some_and(|checks| checks.iter().any(|check| check["name"] == "gateway"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_gateway_passes_as_one() {
        assert!(is_gateway_health(
            br#"{"ok":true,"service":"meshy-dcc-gateway"}"#
        ));
        for other in [
            &br#"{"ok":true}"#[..],
            br#"{"service":"another"}"#,
            b"ok",
            b"",
        ] {
            assert!(!is_gateway_health(other));
        }

        assert!(is_gateway_ready(
            br#"{"ok":true,"checks":[{"name":"gateway","ok":true}]}"#
        ));
        for other in [
            &br#"{"ok":false,"checks":[{"name":"gateway","ok":false}]}"#[..],
            br#"{"ok":true}"#,
            br#"{"ok":true,"checks":[{"name":"database"}]}"#,
            b"not-json",
        ] {
            assert!(!is_gateway_ready(other));
        }
    }
}
