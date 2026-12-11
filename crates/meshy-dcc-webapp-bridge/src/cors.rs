//! Scoped Origin and CORS guard exclusively for `/webapp/v1/*`.
//!
//! Global gateway routes (`/mcp`, `/v1/*`, `/admin/*`, `/marketplace/ws`) stay
//! strictly loopback-only under the gateway's own origin guard. Only
//! `/webapp/v1/*` mounts this middleware, which accepts the exact built-in
//! Meshy webapp origins, loopback origins, and exact opt-in dev/staging origins
//! from `MESHY_DCC_WEBAPP_ALLOWED_ORIGINS` (never wildcards).

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use meshy_dcc_gateway::ExtensionContext;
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

fn header_str(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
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

/// True for exact `http://localhost[:port]`, `http://127.0.0.1[:port]`, or `http://[::1][:port]`.
fn is_loopback_http_origin(raw: &str) -> bool {
    let trimmed = raw.trim().trim_end_matches('/');
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if (parsed.path() != "/" && !parsed.path().is_empty())
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn env_extra_origins(env_value: Option<&str>) -> Vec<String> {
    let Some(raw) = env_value else {
        return Vec::new();
    };
    raw.split(',').filter_map(normalize_exact_origin).collect()
}

/// Check whether `origin` is permitted to access `/webapp/v1/*`.
#[must_use]
pub fn webapp_origin_allowed(origin: &str) -> bool {
    let env_val = std::env::var(WEBAPP_ALLOWED_ORIGINS_ENV).ok();
    webapp_origin_allowed_with_extra(origin, env_val.as_deref())
}

/// Pure helper for testing exact origin matching with an explicit env value.
#[must_use]
pub fn webapp_origin_allowed_with_extra(origin: &str, extra_env: Option<&str>) -> bool {
    if is_loopback_http_origin(origin) {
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
    req: Request<Body>,
    next: Next,
) -> Response {
    let origin = header_str(req.headers(), header::ORIGIN).map(str::to_owned);
    let host = header_str(req.headers(), header::HOST).map(str::to_owned);
    let from_browser = origin.is_some() || req.headers().contains_key("sec-fetch-site");

    if from_browser {
        if !host
            .as_deref()
            .is_some_and(|host| context.host_allowed(host))
        {
            return forbidden(
                "host_not_allowed",
                "this host header is not allowed from a browser; reach the gateway via localhost or a loopback IP"
                    .to_string(),
            );
        }
        if let Some(ref origin_val) = origin
            && !webapp_origin_allowed(origin_val)
        {
            return forbidden(
                "origin_not_allowed",
                format!(
                    "origin {origin_val} is not allowed on /webapp/v1/*; configure {WEBAPP_ALLOWED_ORIGINS_ENV} for local development origins"
                ),
            );
        }
    }

    if req.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        attach_cors_headers(resp.headers_mut(), origin.as_deref(), true);
        return resp;
    }

    let mut resp = next.run(req).await;
    if origin.is_some() {
        attach_cors_headers(resp.headers_mut(), origin.as_deref(), false);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_and_loopback_origins_match_strictly() {
        for ok in [
            "https://www.meshy.ai",
            "https://meshy.ai",
            "https://app.meshy.ai",
            "https://www.meshy.cn",
            "https://meshy.cn",
            "http://localhost:3000",
            "http://localhost",
            "http://127.0.0.1:5173",
            "http://127.0.0.1",
            "http://[::1]:3000",
        ] {
            assert!(
                webapp_origin_allowed_with_extra(ok, None),
                "expected allowed: {ok}"
            );
        }

        for bad in [
            "https://evil.example",
            "https://www.meshy.ai.evil.example",
            "http://www.meshy.ai",
            "https://sub.meshy.ai",
            "https://www.meshy.ai:8443",
            "https://www.meshy.ai/path",
            "http://192.168.1.5:3000",
            "null",
            "file:///tmp/index.html",
            "*",
        ] {
            assert!(
                !webapp_origin_allowed_with_extra(bad, None),
                "expected rejected: {bad}"
            );
        }
    }

    #[test]
    fn env_extra_origins_accept_exact_entries_and_ignore_wildcards() {
        let extra =
            Some("https://staging.example.com, *, https://*.example.com, http://10.0.0.2:3000");
        assert!(webapp_origin_allowed_with_extra(
            "https://staging.example.com",
            extra
        ));
        assert!(webapp_origin_allowed_with_extra(
            "http://10.0.0.2:3000",
            extra
        ));
        assert!(!webapp_origin_allowed_with_extra(
            "https://anything.example.com",
            extra
        ));
        assert!(!webapp_origin_allowed_with_extra(
            "https://evil.example",
            extra
        ));
    }
}
