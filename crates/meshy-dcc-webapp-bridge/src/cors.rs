//! Scoped Origin and CORS guard exclusively for `/webapp/v1/*`.
//!
//! Global gateway routes (`/mcp`, `/v1/*`, `/admin/*`, `/marketplace/ws`) stay
//! strictly same-origin under the gateway's own origin guard and
//! `own_page_only`. Only `/webapp/v1/*` mounts this middleware, which accepts
//! browser requests only on an exact loopback `Host` (`127.0.0.1:<port>`,
//! `localhost:<port>`, or `[::1]:<port>`) and only from the exact built-in
//! Meshy webapp origins, the gateway's own page on the same port, or exact
//! opt-in dev/staging origins from `MESHY_DCC_WEBAPP_ALLOWED_ORIGINS` (never
//! wildcards).

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use meshy_dcc_gateway::ExtensionContext;
use meshy_dcc_gateway::origin_guard::{
    fetch_site_allowed_without_origin, is_exact_loopback_authority,
};
use serde_json::json;

/// Environment variable for opt-in exact webapp origins (comma-separated, no wildcards).
pub const WEBAPP_ALLOWED_ORIGINS_ENV: &str = "MESHY_DCC_WEBAPP_ALLOWED_ORIGINS";

/// Built-in exact production webapp origins.
pub const BUILTIN_WEBAPP_ORIGINS: &[&str] = &[
    "https://www.meshy.ai",
    "https://meshy.ai",
    "https://app.meshy.ai",
    "https://www.meshy.cn",
    "https://meshy.cn",
];

const ALLOW_METHODS: &str = "GET, POST, OPTIONS";
const ALLOW_HEADERS: &str = "Content-Type, Accept, X-Meshy-Request-Id";
const ACCESS_CONTROL_ALLOW_PRIVATE_NETWORK: &str = "access-control-allow-private-network";

/// Header `name`, if sent: once, as valid text. Sent more than once, or not
/// valid text, it is rejected.
fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    value.to_str().map(Some).map_err(|_| ())
}

/// Normalize an exact origin string (`scheme://host[:port]`) with no path/query/userinfo.
fn normalize_exact_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "*" || trimmed.contains('*') {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if parsed.path() != "/" && !parsed.path().is_empty() {
        return None;
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let default_port = match scheme {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    match parsed.port() {
        Some(port) if port != default_port => Some(format!("{scheme}://{host}:{port}")),
        _ => Some(format!("{scheme}://{host}")),
    }
}

fn exact_loopback_parts(authority: &str) -> Option<(&str, &str)> {
    let trimmed = authority.trim();
    if !is_exact_loopback_authority(trimmed) {
        return None;
    }
    trimmed.rsplit_once(':')
}

/// Whether `origin` is the gateway's own loopback page matching `host`'s port
/// (`http://127.0.0.1:<port>`, `http://localhost:<port>`, or `http://[::1]:<port>`
/// when `host` is `[::1]:<port>`). Different loopback ports (such as a local
/// dev server on `http://localhost:3000`) are refused.
fn is_gateway_own_origin(origin: &str, host: &str) -> bool {
    let Some((req_host, req_port)) = exact_loopback_parts(host) else {
        return false;
    };
    let Some(origin_authority) = origin.trim().strip_prefix("http://") else {
        return false;
    };
    let Some((origin_host, origin_port)) = exact_loopback_parts(origin_authority) else {
        return false;
    };
    if origin_port != req_port {
        return false;
    }
    if origin_host.eq_ignore_ascii_case(req_host) {
        return true;
    }
    let is_ipv4_or_localhost = |h: &str| h == "127.0.0.1" || h.eq_ignore_ascii_case("localhost");
    is_ipv4_or_localhost(origin_host) && is_ipv4_or_localhost(req_host)
}

fn env_extra_origins(env_value: Option<&str>) -> Vec<String> {
    let Some(raw) = env_value else {
        return Vec::new();
    };
    raw.split(',').filter_map(normalize_exact_origin).collect()
}

/// Check whether `origin` is permitted to access `/webapp/v1/*` without a
/// request `Host` context (checks built-in production origins and
/// `MESHY_DCC_WEBAPP_ALLOWED_ORIGINS`).
#[must_use]
pub fn webapp_origin_allowed(origin: &str) -> bool {
    webapp_origin_allowed_for_host(origin, None)
}

/// Check whether `origin` is permitted to access `/webapp/v1/*` for a request
/// naming `host` in its `Host` header.
#[must_use]
pub fn webapp_origin_allowed_for_host(origin: &str, host: Option<&str>) -> bool {
    let env_val = std::env::var(WEBAPP_ALLOWED_ORIGINS_ENV).ok();
    webapp_origin_allowed_with_extra(origin, host, env_val.as_deref())
}

/// Pure helper for testing exact origin matching with an explicit `Host` and
/// env allowlist value.
#[must_use]
pub fn webapp_origin_allowed_with_extra(
    origin: &str,
    host: Option<&str>,
    extra_env: Option<&str>,
) -> bool {
    if host.is_some_and(|h| is_gateway_own_origin(origin, h)) {
        return true;
    }
    let Some(normalized) = normalize_exact_origin(origin) else {
        return false;
    };
    if BUILTIN_WEBAPP_ORIGINS
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&normalized))
    {
        return true;
    }
    env_extra_origins(extra_env)
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&normalized))
}

fn forbidden(code: &str, message: String) -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(json!({
            "status": "error",
            "code": code,
            "message": message,
            "retryable": false,
            "legacy_fallback": false,
        })),
    )
        .into_response()
}

fn attach_cors_headers(headers: &mut HeaderMap, origin: Option<&str>, is_preflight: bool) {
    if let Some(origin) = origin
        && let Ok(val) = HeaderValue::from_str(origin)
    {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
    }
    headers.insert(
        header::HeaderName::from_static(ACCESS_CONTROL_ALLOW_PRIVATE_NETWORK),
        HeaderValue::from_static("true"),
    );
    if is_preflight {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static(ALLOW_METHODS),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(ALLOW_HEADERS),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
        headers.insert(
            header::VARY,
            HeaderValue::from_static(
                "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network",
            ),
        );
    } else {
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
}

/// Scoped Origin + CORS + Private Network Access middleware for `/webapp/v1/*`.
pub async fn webapp_origin_cors_middleware(
    State(context): State<ExtensionContext>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let import = req.uri().path() == "/import" && req.method() == Method::POST;
    let received_at = std::time::SystemTime::now();
    if import {
        req.extensions_mut()
            .insert(meshy_dcc_gateway::import::ImportArrival(received_at));
    }
    let forbidden = |code: &str, message: String| {
        if import {
            crate::usage::refused("", code, received_at);
        }
        forbidden(code, message)
    };
    let has_origin = req.headers().contains_key(header::ORIGIN);
    let has_fetch_site = req.headers().contains_key("sec-fetch-site");
    let from_browser = has_origin || has_fetch_site;

    let mut allowed_origin: Option<String> = None;
    if from_browser {
        let Ok(Some(host)) = single_header(req.headers(), header::HOST.as_str()) else {
            return forbidden(
                "host_not_allowed",
                "this host header is not allowed from a browser; reach the gateway via 127.0.0.1, localhost, or [::1] with a port"
                    .to_string(),
            );
        };
        let host = host.trim();
        if !context.is_exact_loopback_host(host) {
            return forbidden(
                "host_not_allowed",
                "this host header is not allowed from a browser; reach the gateway via 127.0.0.1, localhost, or [::1] with a port"
                    .to_string(),
            );
        }
        if single_header(req.headers(), "sec-fetch-site").is_err() {
            return forbidden(
                "origin_not_allowed",
                "invalid or repeated Sec-Fetch-Site header".to_string(),
            );
        }
        if has_origin {
            let Ok(Some(origin_val)) = single_header(req.headers(), header::ORIGIN.as_str()) else {
                return forbidden(
                    "origin_not_allowed",
                    "invalid or repeated Origin header".to_string(),
                );
            };
            if !webapp_origin_allowed_for_host(origin_val, Some(host)) {
                return forbidden(
                    "origin_not_allowed",
                    format!(
                        "origin {origin_val} is not allowed on /webapp/v1/*; configure {WEBAPP_ALLOWED_ORIGINS_ENV} for local development origins"
                    ),
                );
            }
            allowed_origin = Some(origin_val.to_owned());
        } else {
            let Ok(Some(site)) = single_header(req.headers(), "sec-fetch-site") else {
                return forbidden(
                    "origin_not_allowed",
                    "invalid or repeated Sec-Fetch-Site header".to_string(),
                );
            };
            if !fetch_site_allowed_without_origin(site) {
                return forbidden(
                    "origin_not_allowed",
                    format!(
                        "cross-site browser requests without an allowed Origin are not allowed on /webapp/v1/* (Sec-Fetch-Site: {site})"
                    ),
                );
            }
        }
    }

    if req.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        attach_cors_headers(resp.headers_mut(), allowed_origin.as_deref(), true);
        return resp;
    }

    let mut resp = next.run(req).await;
    if import && resp.status() == StatusCode::PAYLOAD_TOO_LARGE {
        crate::usage::refused("", "payload_too_large", received_at);
    }
    if allowed_origin.is_some() {
        attach_cors_headers(resp.headers_mut(), allowed_origin.as_deref(), false);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_and_own_page_origins_match_strictly() {
        let gateway_host = Some("127.0.0.1:19765");
        for ok in [
            "https://www.meshy.ai",
            "https://meshy.ai",
            "https://app.meshy.ai",
            "https://www.meshy.cn",
            "https://meshy.cn",
            "http://127.0.0.1:19765",
            "http://localhost:19765",
        ] {
            assert!(
                webapp_origin_allowed_with_extra(ok, gateway_host, None),
                "expected allowed: {ok}"
            );
        }
        assert!(webapp_origin_allowed_with_extra(
            "http://127.0.0.1:19765",
            Some("localhost:19765"),
            None
        ));
        assert!(webapp_origin_allowed_with_extra(
            "http://localhost:19765",
            Some("localhost:19765"),
            None
        ));
        assert!(webapp_origin_allowed_with_extra(
            "http://[::1]:19765",
            Some("[::1]:19765"),
            None
        ));

        for bad in [
            "https://evil.example",
            "https://www.meshy.ai.evil.example",
            "http://www.meshy.ai",
            "https://sub.meshy.ai",
            "https://www.meshy.ai:8443",
            "https://www.meshy.ai/path",
            "http://192.168.1.5:3000",
            // Arbitrary loopback ports and portless loopback origins must be refused.
            "http://localhost:3000",
            "http://localhost",
            "http://127.0.0.1:5173",
            "http://127.0.0.1",
            "http://[::1]:3000",
            "http://127.0.0.2:19765",
            "http://sub.localhost:19765",
            "https://127.0.0.1:19765",
            "null",
            "file:///tmp/index.html",
            "*",
        ] {
            assert!(
                !webapp_origin_allowed_with_extra(bad, gateway_host, None),
                "expected rejected: {bad}"
            );
        }
    }

    #[test]
    fn env_extra_origins_accept_exact_entries_and_ignore_wildcards() {
        let extra = Some(
            "https://staging.example.com, *, https://*.example.com, http://10.0.0.2:3000, http://localhost:3000",
        );
        assert!(webapp_origin_allowed_with_extra(
            "https://staging.example.com",
            Some("127.0.0.1:19765"),
            extra
        ));
        assert!(webapp_origin_allowed_with_extra(
            "http://10.0.0.2:3000",
            Some("127.0.0.1:19765"),
            extra
        ));
        assert!(webapp_origin_allowed_with_extra(
            "http://localhost:3000",
            Some("127.0.0.1:19765"),
            extra
        ));
        assert!(!webapp_origin_allowed_with_extra(
            "http://localhost:4000",
            Some("127.0.0.1:19765"),
            extra
        ));
        assert!(!webapp_origin_allowed_with_extra(
            "https://anything.example.com",
            Some("127.0.0.1:19765"),
            extra
        ));
        assert!(!webapp_origin_allowed_with_extra(
            "https://evil.example",
            Some("127.0.0.1:19765"),
            extra
        ));
    }
}
