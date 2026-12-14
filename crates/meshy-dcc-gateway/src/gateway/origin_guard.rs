//! Browser guard for every gateway route.
//!
//! Any web page the user opens can send requests to `127.0.0.1:19765`, and a
//! page on a domain that re-resolves to 127.0.0.1 (DNS rebinding) even looks
//! same-origin. Browser requests (they carry `Origin` or `Sec-Fetch-Site`) are
//! therefore accepted only when:
//!
//! - the `Host` they name cannot be rebound: an IP literal, `localhost`,
//!   `*.localhost`, or a name in `MESHY_DCC_GATEWAY_ALLOWED_HOSTS`; and
//! - if `Origin` is present, it is the exact same origin as `Host`
//!   (`http(s)://<Host>`) or listed in `MESHY_DCC_GATEWAY_ALLOWED_ORIGINS`;
//! - if `Origin` is absent and `Sec-Fetch-Site` is present, `Sec-Fetch-Site`
//!   is `same-origin` or `none` (never `cross-site`, `same-site`, or unknown).
//!
//! Non-browser clients (the CLI, adapters, curl) send neither header and are
//! not affected, so remote CLI profiles and LAN registration keep working. A
//! remote browser that opens `http://<gateway IP>:19765/admin/` is same-origin
//! and passes; one that uses a host name needs that name in
//! `MESHY_DCC_GATEWAY_ALLOWED_HOSTS`. Both lists are comma-separated; `*`
//! allows everything.
//!
//! Sensitive and mutating routes also mount [`own_page_only`], which accepts
//! browser requests only from the gateway's own loopback page regardless of
//! `MESHY_DCC_GATEWAY_ALLOWED_HOSTS` and `MESHY_DCC_GATEWAY_ALLOWED_ORIGINS`.
//!
//! The connect page and its buttons (every path under `/connect`) are mounted
//! outside this guard and the gateway's CORS: they check their own requests,
//! more strictly, ignore both allowlists, and answer even their refusals with
//! headers that forbid framing (`gateway::connect`).

use std::net::IpAddr;
use std::sync::OnceLock;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;

pub const ALLOWED_HOSTS_ENV: &str = "MESHY_DCC_GATEWAY_ALLOWED_HOSTS";
pub const ALLOWED_ORIGINS_ENV: &str = "MESHY_DCC_GATEWAY_ALLOWED_ORIGINS";

/// `host[:port]` → lowercase host without brackets or port.
fn host_name(authority: &str) -> String {
    let authority = authority.trim().to_ascii_lowercase();
    if let Some(rest) = authority.strip_prefix('[') {
        if let Some((ip, tail)) = rest.split_once(']') {
            let valid_tail = tail.is_empty()
                || tail.strip_prefix(':').is_some_and(|port| {
                    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
                });
            if valid_tail {
                return ip.to_string();
            }
        }
        return authority;
    }
    match authority.rsplit_once(':') {
        Some((host, port))
            if !host.contains(':')
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            host.to_string()
        }
        _ => authority,
    }
}

fn is_loopback_name(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Parsed comma-separated allowlist from an environment variable.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AllowList {
    allow_all: bool,
    entries: Vec<String>,
}

impl AllowList {
    fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self {
                allow_all: false,
                entries: Vec::new(),
            };
        };
        let mut allow_all = false;
        let mut entries = Vec::new();
        for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if item == "*" {
                allow_all = true;
                entries.clear();
                break;
            }
            let normalized = item.to_ascii_lowercase();
            if !entries.contains(&normalized) {
                entries.push(normalized);
            }
        }
        Self { allow_all, entries }
    }

    fn from_env(env: &str) -> Self {
        Self::parse(std::env::var(env).ok().as_deref())
    }

    fn contains(&self, value: &str) -> bool {
        self.allow_all
            || self
                .entries
                .iter()
                .any(|item| item.eq_ignore_ascii_case(value))
    }
}

#[cfg_attr(test, allow(dead_code))]
fn cached_list<'a>(cache: &'a OnceLock<AllowList>, env: &str) -> &'a AllowList {
    cache.get_or_init(|| AllowList::from_env(env))
}

fn allowed_hosts_contains(host: &str) -> bool {
    #[cfg(not(test))]
    {
        static ALLOWED_HOSTS: OnceLock<AllowList> = OnceLock::new();
        cached_list(&ALLOWED_HOSTS, ALLOWED_HOSTS_ENV).contains(host)
    }
    #[cfg(test)]
    {
        // Unit tests mutate ALLOWED_HOSTS_ENV across cases in one process.
        AllowList::from_env(ALLOWED_HOSTS_ENV).contains(host)
    }
}

fn allowed_origins_contains(origin: &str) -> bool {
    #[cfg(not(test))]
    {
        static ALLOWED_ORIGINS: OnceLock<AllowList> = OnceLock::new();
        cached_list(&ALLOWED_ORIGINS, ALLOWED_ORIGINS_ENV).contains(origin)
    }
    #[cfg(test)]
    {
        // Unit tests mutate ALLOWED_ORIGINS_ENV across cases in one process.
        AllowList::from_env(ALLOWED_ORIGINS_ENV).contains(origin)
    }
}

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

/// Whether `Sec-Fetch-Site` permits a browser request that carries no `Origin`.
///
/// Only `same-origin` (e.g. a same-origin GET) and `none` (direct address bar
/// navigation / bookmark) are permitted; `cross-site`, `same-site`, empty, and
/// unknown values are refused.
#[must_use]
pub fn fetch_site_allowed_without_origin(site: &str) -> bool {
    let trimmed = site.trim();
    trimmed.eq_ignore_ascii_case("same-origin") || trimmed.eq_ignore_ascii_case("none")
}

/// Whether `authority` (`host[:port]`) names this computer.
pub(crate) fn is_loopback_authority(authority: &str) -> bool {
    is_loopback_name(&host_name(authority))
}

/// Whether `authority` is `127.0.0.1:<port>`, `localhost:<port>` or
/// `[::1]:<port>`, the port written as a browser writes one (1-65535, no
/// leading zero): how a browser on this computer names the gateway. Neither
/// other loopback names nor `MESHY_DCC_GATEWAY_ALLOWED_HOSTS` count.
#[must_use]
pub fn is_exact_loopback_authority(authority: &str) -> bool {
    let Some((host, port)) = authority.trim().rsplit_once(':') else {
        return false;
    };
    !port.starts_with('0')
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
        && (host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "[::1]")
}

/// Whether `authority` (`host[:port]`) may name this gateway: an IP literal, a
/// loopback name, or a host listed in `MESHY_DCC_GATEWAY_ALLOWED_HOSTS`.
pub fn host_allowed(authority: &str) -> bool {
    let host = host_name(authority);
    host.parse::<IpAddr>().is_ok() || is_loopback_name(&host) || allowed_hosts_contains(&host)
}

/// Whether a browser `Origin` may talk to a gateway reached as `host`.
///
/// Accepts only an exact same-origin match (`http(s)://<Host>`) or an entry in
/// `MESHY_DCC_GATEWAY_ALLOWED_ORIGINS`. Arbitrary cross-port loopback origins
/// (such as `http://localhost:3000` talking to port `19765`) are refused.
pub fn origin_allowed(origin: &str, host: Option<&str>) -> bool {
    if allowed_origins_contains(origin.trim_end_matches('/')) {
        return true;
    }
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false; // `null`, `file://`, extension schemes
    };
    let authority = authority.trim_end_matches('/');
    let Some(host) = host else {
        return false;
    };
    authority.eq_ignore_ascii_case(host.trim())
}

/// CORS that answers only the origins [`origin_guard`] accepts.
pub fn cors_layer() -> tower_http::cors::CorsLayer {
    use tower_http::cors::{AllowOrigin, Any, CorsLayer};
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(cors_origin_allowed))
        .allow_methods(Any)
        .allow_headers(Any)
}

/// The CORS predicate: reflect only origins the guard would let through.
pub fn cors_origin_allowed(origin: &HeaderValue, parts: &axum::http::request::Parts) -> bool {
    let Ok(Some(host)) = single_header(&parts.headers, header::HOST.as_str()) else {
        return false;
    };
    if !host_allowed(host) {
        return false;
    }
    let Ok(Some(origin_str)) = single_header(&parts.headers, header::ORIGIN.as_str()) else {
        return false;
    };
    origin
        .to_str()
        .is_ok_and(|value| value == origin_str && origin_allowed(value, Some(host)))
}

pub async fn origin_guard(req: Request<Body>, next: Next) -> Response {
    let headers = req.headers();
    let has_origin = headers.contains_key(header::ORIGIN);
    let has_fetch_site = headers.contains_key("sec-fetch-site");
    let from_browser = has_origin || has_fetch_site;
    if from_browser {
        let Ok(Some(host)) = single_header(headers, header::HOST.as_str()) else {
            return blocked(format!(
                "this address is not allowed from a browser; open the gateway by IP address or localhost, or add the host name to {ALLOWED_HOSTS_ENV}"
            ));
        };
        if !host_allowed(host) {
            return blocked(format!(
                "this address is not allowed from a browser; open the gateway by IP address or localhost, or add the host name to {ALLOWED_HOSTS_ENV}"
            ));
        }
        if single_header(headers, "sec-fetch-site").is_err() {
            return blocked("invalid or repeated Sec-Fetch-Site header".to_string());
        }
        if has_origin {
            let Ok(Some(origin)) = single_header(headers, header::ORIGIN.as_str()) else {
                return blocked("invalid or repeated Origin header".to_string());
            };
            if !origin_allowed(origin, Some(host)) {
                return blocked(format!(
                    "requests from {origin} are not allowed; add it to {ALLOWED_ORIGINS_ENV} on the gateway to allow it"
                ));
            }
        } else {
            let Ok(Some(site)) = single_header(headers, "sec-fetch-site") else {
                return blocked("invalid or repeated Sec-Fetch-Site header".to_string());
            };
            if !fetch_site_allowed_without_origin(site) {
                return blocked(format!(
                    "cross-site browser requests without an allowed Origin are not allowed (Sec-Fetch-Site: {site})"
                ));
            }
        }
    }
    next.run(req).await
}

/// Standard `403 origin_not_allowed` refusal for routes restricted to the
/// gateway's own loopback pages.
pub(crate) fn own_page_forbidden() -> Response {
    blocked("only the Meshy DCC window of this gateway can make this request".into())
}

/// Route layer: a browser may call this only from the gateway's own loopback
/// pages.
///
/// Non-browser clients (the CLI, adapters, curl) send neither `Origin` nor
/// `Sec-Fetch-Site` and pass untouched. The allowlist environment variables of
/// [`origin_guard`] (`MESHY_DCC_GATEWAY_ALLOWED_HOSTS` and
/// `MESHY_DCC_GATEWAY_ALLOWED_ORIGINS`) do not apply here.
pub async fn own_page_only(req: Request<Body>, next: Next) -> Response {
    if !from_own_page(req.headers()) {
        return own_page_forbidden();
    }
    next.run(req).await
}

/// Whether a request comes from a page this gateway served, or from a program
/// that is not a browser (no `Origin` and no `Sec-Fetch-Site`).
pub(crate) fn from_own_page(headers: &HeaderMap) -> bool {
    let has_origin = headers.contains_key(header::ORIGIN);
    let has_fetch_site = headers.contains_key("sec-fetch-site");
    if !has_origin && !has_fetch_site {
        return true;
    }
    // A single loopback address the browser cannot have reached by DNS rebinding.
    let Ok(Some(host)) = single_header(headers, header::HOST.as_str()) else {
        return false;
    };
    let host = host.trim();
    if !is_loopback_authority(host) {
        return false;
    }
    let Ok(fetch_site) = single_header(headers, "sec-fetch-site") else {
        return false;
    };
    if let Some(site) = fetch_site
        && !site.trim().eq_ignore_ascii_case("same-origin")
    {
        return false;
    }
    if has_origin {
        let Ok(Some(origin)) = single_header(headers, header::ORIGIN.as_str()) else {
            return false;
        };
        origin
            .strip_prefix("http://")
            .is_some_and(|authority| authority.eq_ignore_ascii_case(host))
    } else {
        // Same-origin GET requests carry no `Origin`.
        fetch_site.is_some_and(|site| site.trim().eq_ignore_ascii_case("same-origin"))
    }
}

fn blocked(message: String) -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(json!({"ok": false, "error": "origin_not_allowed", "message": message})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_same_origin_is_allowed_and_cross_port_loopback_is_refused() {
        assert!(origin_allowed(
            "http://127.0.0.1:19765",
            Some("127.0.0.1:19765")
        ));
        assert!(origin_allowed(
            "http://localhost:19765",
            Some("localhost:19765")
        ));
        assert!(origin_allowed(
            "http://192.168.1.20:19765",
            Some("192.168.1.20:19765")
        ));
        assert!(origin_allowed("http://[::1]:19765", Some("[::1]:19765")));

        // Cross-port and cross-host loopback origins are refused by default.
        assert!(!origin_allowed(
            "http://localhost:3000",
            Some("127.0.0.1:19765")
        ));
        assert!(!origin_allowed(
            "http://127.0.0.1:5173",
            Some("127.0.0.1:19765")
        ));
        assert!(!origin_allowed(
            "http://127.0.0.1:5173",
            Some("localhost:19765")
        ));
        assert!(!origin_allowed(
            "http://localhost:19765",
            Some("127.0.0.1:19765")
        ));
        assert!(!origin_allowed("http://[::1]:3000", Some("[::1]:19765")));
    }

    #[test]
    fn other_sites_are_refused() {
        assert!(!origin_allowed(
            "https://evil.example",
            Some("127.0.0.1:19765")
        ));
        assert!(!origin_allowed("null", Some("127.0.0.1:19765")));
        assert!(!origin_allowed(
            "http://192.168.1.9:19765",
            Some("192.168.1.20:19765")
        ));
        assert!(!origin_allowed("http://127.0.0.1:19765", None));
    }

    #[test]
    fn fetch_site_without_origin_only_allows_same_origin_and_none() {
        assert!(fetch_site_allowed_without_origin("same-origin"));
        assert!(fetch_site_allowed_without_origin("none"));
        assert!(fetch_site_allowed_without_origin(" SAME-ORIGIN "));
        assert!(fetch_site_allowed_without_origin("None"));

        for refused in [
            "cross-site",
            "same-site",
            "",
            " ",
            "elsewhere",
            "same-origin, cross-site",
        ] {
            assert!(!fetch_site_allowed_without_origin(refused), "{refused:?}");
        }
    }

    #[test]
    fn only_the_exact_loopback_names_name_the_gateway_for_its_pages() {
        for allowed in [
            "127.0.0.1:19765",
            "localhost:19765",
            "LOCALHOST:29541",
            "[::1]:19765",
            "127.0.0.1:1",
            "127.0.0.1:65535",
        ] {
            assert!(is_exact_loopback_authority(allowed), "{allowed}");
        }
        for refused in [
            "127.0.0.1",
            "127.0.0.1:",
            "127.0.0.2:19765",
            "app.localhost:19765",
            "192.168.1.20:19765",
            "[::1]",
            "evil.example:19765",
            "127.0.0.1:19765.evil.example",
            "127.0.0.1:x",
            "",
            // Not a port.
            "127.0.0.1:0",
            "127.0.0.1:00",
            "127.0.0.1:65536",
            "127.0.0.1:999999",
            "localhost:019765",
        ] {
            assert!(!is_exact_loopback_authority(refused), "{refused}");
        }
    }

    #[test]
    fn rebindable_host_names_are_refused() {
        assert!(host_allowed("127.0.0.1:19765"));
        assert!(host_allowed("localhost:19765"));
        assert!(host_allowed("10.0.0.5:19765"));
        assert!(host_allowed("[::1]:19765"));
        assert!(!host_allowed("evil.example:19765"));
        assert!(!host_allowed("studio-pc.local:19765"));
        assert!(!host_allowed("[::1]evil.example:19765"));
        assert!(!host_allowed("127.0.0.1:"));
    }

    #[tokio::test]
    async fn middleware_blocks_cross_port_and_cross_site_without_origin_and_allows_cli() {
        use axum::{Router, routing};
        use tower::ServiceExt;

        let app = Router::new()
            .route("/health", routing::get(|| async { "ok" }))
            .route(
                "/mcp",
                routing::post(|| async { "ok" })
                    .route_layer(axum::middleware::from_fn(own_page_only)),
            )
            .route(
                "/v1/call",
                routing::post(|| async { "ok" })
                    .route_layer(axum::middleware::from_fn(own_page_only)),
            )
            .layer(axum::middleware::from_fn(origin_guard))
            .layer(cors_layer());

        let send = |method: &str, uri: &str, headers: &[(&str, &str)]| {
            let mut req = Request::builder().method(method).uri(uri);
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            let req = req.body(Body::empty()).unwrap();
            let app = app.clone();
            async move {
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let headers = resp.headers().clone();
                (status, headers)
            }
        };

        // Cross-port loopback Origin -> 403 and no CORS reflection.
        for (method, uri) in [("GET", "/health"), ("POST", "/mcp"), ("POST", "/v1/call")] {
            let (status, headers) = send(
                method,
                uri,
                &[
                    ("host", "127.0.0.1:19765"),
                    ("origin", "http://localhost:3000"),
                ],
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            assert!(
                headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
                "{method} {uri}"
            );
        }

        // Missing Origin + Sec-Fetch-Site: cross-site / same-site / empty / unknown -> 403, no CORS.
        for site in ["cross-site", "same-site", "", "unknown"] {
            for (method, uri) in [("GET", "/health"), ("POST", "/mcp"), ("POST", "/v1/call")] {
                let (status, headers) = send(
                    method,
                    uri,
                    &[("host", "127.0.0.1:19765"), ("sec-fetch-site", site)],
                )
                .await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{site} {method} {uri}");
                assert!(
                    headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
                    "{site} {method} {uri}"
                );
            }
        }

        // Missing Origin + Sec-Fetch-Site: same-origin or none passes origin_guard on /health.
        for site in ["same-origin", "none"] {
            let (status, _) = send(
                "GET",
                "/health",
                &[("host", "127.0.0.1:19765"), ("sec-fetch-site", site)],
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{site}");
        }

        // DNS rebinding preflight gets NO CORS reflection.
        let (_, preflight_headers) = send(
            "OPTIONS",
            "/health",
            &[
                ("host", "evil.example:19765"),
                ("origin", "http://evil.example:19765"),
                ("access-control-request-method", "GET"),
            ],
        )
        .await;
        assert!(
            preflight_headers
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );

        // Non-browser CLI/adapter requests (no Origin, no Sec-Fetch-Site) succeed.
        for (method, uri) in [("GET", "/health"), ("POST", "/mcp"), ("POST", "/v1/call")] {
            let (status, _) = send(method, uri, &[("host", "127.0.0.1:19765")]).await;
            assert_eq!(status, StatusCode::OK, "CLI {method} {uri}");
        }
    }

    #[test]
    fn allow_list_parses_wildcards_and_matches_case_insensitively() {
        let unset = AllowList::parse(None);
        assert!(!unset.contains("example.com"));
        assert!(!unset.contains(""));

        let empty = AllowList::parse(Some(" , , "));
        assert!(!empty.contains(""));
        assert!(!empty.contains("example.com"));

        let wildcard = AllowList::parse(Some("alpha.example, *"));
        assert!(wildcard.allow_all);
        assert!(wildcard.contains("anything.example"));

        let listed = AllowList::parse(Some("Foo.Example, http://Bar.Example:3000 , foo.example"));
        assert!(!listed.allow_all);
        assert_eq!(listed.entries.len(), 2);
        assert!(listed.contains("foo.example"));
        assert!(listed.contains("FOO.EXAMPLE"));
        assert!(listed.contains("http://bar.example:3000"));
        assert!(listed.contains("HTTP://BAR.EXAMPLE:3000"));
        assert!(!listed.contains("baz.example"));
        assert!(!listed.contains("foo.example:8080"));
    }

    #[test]
    fn cached_list_caches_in_oncelock_and_ignores_subsequent_env_mutations() {
        const TEST_ENV: &str = "MESHY_DCC_TEST_ORIGIN_GUARD_ONCELOCK";
        let cache: OnceLock<AllowList> = OnceLock::new();
        // SAFETY: TEST_ENV is unique to this test.
        unsafe {
            std::env::set_var(TEST_ENV, "alpha.example.test, Beta.Example.Test");
        }
        let first = cached_list(&cache, TEST_ENV);
        assert!(first.contains("alpha.example.test"));
        assert!(first.contains("beta.example.test"));
        assert!(!first.contains("gamma.example.test"));

        // Mutating or removing the env var must not change the cached AllowList.
        // SAFETY: TEST_ENV is unique to this test.
        unsafe {
            std::env::set_var(TEST_ENV, "gamma.example.test");
        }
        let second = cached_list(&cache, TEST_ENV);
        assert!(second.contains("alpha.example.test"));
        assert!(second.contains("beta.example.test"));
        assert!(!second.contains("gamma.example.test"));

        // SAFETY: TEST_ENV is unique to this test.
        unsafe {
            std::env::remove_var(TEST_ENV);
        }
        let third = cached_list(&cache, TEST_ENV);
        assert!(third.contains("alpha.example.test"));
        assert!(!third.contains("gamma.example.test"));
    }
}
