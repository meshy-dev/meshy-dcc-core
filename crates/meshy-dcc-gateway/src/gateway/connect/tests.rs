//! The connect page: what it shows, who may load it, and its two buttons.
//!
//! The tests serve the whole gateway router with the management page, so
//! the gateway-wide origin guard and CORS run as well. Requests come from a
//! loopback peer unless a test says otherwise. Credentials live in a
//! temporary directory; the issuer is a local stand-in, or an address
//! nothing listens on.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::{any, post};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tower::ServiceExt;

use meshy_dcc_cloud::redeem::REDEEM_PATH;
use meshy_dcc_cloud::{PageLanguage, Region};

use super::page;
use crate::gateway::account::{AccountConfig, AccountState, AccountView};
use crate::gateway::admin::state::AdminState;
use crate::gateway::import::testing::{ContractFixture, gateway_state, spawn, ticket};
use crate::gateway::import::{AwaitingImport, GatewayImports, ImportService};
use crate::gateway::router::build_gateway_router_with_admin;
use crate::gateway::state::GatewayState;

/// The gateway's address in the tests' gateway state.
const HOST: &str = "127.0.0.1:19765";
const OWN_ORIGIN: &str = "http://127.0.0.1:19765";

/// Where the golden pages are kept; `UPDATE_CONNECT_PAGE=1` rewrites them.
const GOLDEN_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/connect-page");

/// A tab Meshy's website opens: a cross-site top-level navigation, without
/// `Origin` or `Referer`.
const FROM_WEBSITE: &[(&str, &str)] = &[
    ("host", HOST),
    ("sec-fetch-site", "cross-site"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-dest", "document"),
    ("sec-fetch-user", "?1"),
];

/// The page's own forms.
const OWN_FORM: &[(&str, &str)] = &[
    ("host", HOST),
    ("origin", OWN_ORIGIN),
    ("sec-fetch-site", "same-origin"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-dest", "document"),
    ("content-type", "application/x-www-form-urlencoded"),
];

/// A program that is not a browser (the CLI, curl).
const PROGRAM: &[(&str, &str)] = &[("host", HOST)];

fn local_peer() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 49152))
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn error(&self) -> Value {
        serde_json::from_str::<Value>(&self.body).unwrap_or(Value::Null)["error"].clone()
    }

    fn location(&self) -> &str {
        self.headers[header::LOCATION].to_str().unwrap()
    }

    /// No page may frame this answer.
    fn assert_unframeable(&self, name: &str) {
        assert_eq!(self.headers[header::X_FRAME_OPTIONS], "DENY", "{name}");
        let policy = self.headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(
            policy.contains("frame-ancestors 'none'"),
            "{name}: {policy}"
        );
    }
}

async fn send(
    router: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
    peer: SocketAddr,
) -> Answer {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(Body::from(body.to_string())).unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    Answer {
        status,
        headers,
        body: String::from_utf8(body.to_vec()).unwrap(),
    }
}

async fn get(router: &Router, uri: &str, headers: &[(&str, &str)]) -> Answer {
    send(router, Method::GET, uri, headers, "", local_peer()).await
}

async fn post_form(router: &Router, uri: &str, headers: &[(&str, &str)], form: &str) -> Answer {
    send(router, Method::POST, uri, headers, form, local_peer()).await
}

/// Credentials in `credentials`, signing in at `issuer`, or at Meshy's own
/// endpoints when `None` (starting a sign-in asks no network).
fn account_config(credentials: &Path, issuer: Option<&str>) -> AccountConfig {
    AccountConfig {
        token_store_dir: Some(credentials.to_path_buf()),
        oauth_issuer_override: issuer.map(str::to_string),
        mcp_url_override: issuer.map(|issuer| format!("{issuer}/mcp")),
        disable_env_api_key: true,
        ..AccountConfig::default()
    }
}

/// A gateway with the management page, its credentials in a temporary
/// directory.
struct Gateway {
    router: Router,
    admin: AdminState,
    gs: GatewayState,
    credentials: tempfile::TempDir,
    _registry: tempfile::TempDir,
}

impl Gateway {
    /// Nobody is signed in, and the issuer is an address nothing listens on.
    fn new() -> Self {
        Self::build(Some("http://127.0.0.1:9"), |_, _| None)
    }

    /// `imports` builds the management page's import service, if not the
    /// default one.
    fn build(
        issuer: Option<&str>,
        imports: impl FnOnce(&GatewayState, &AdminState) -> Option<ImportService>,
    ) -> Self {
        let registry = tempfile::tempdir().unwrap();
        let gs = gateway_state(registry.path());
        Self::build_on(registry, gs, issuer, imports)
    }

    fn build_on(
        registry: tempfile::TempDir,
        gs: GatewayState,
        issuer: Option<&str>,
        imports: impl FnOnce(&GatewayState, &AdminState) -> Option<ImportService>,
    ) -> Self {
        let credentials = tempfile::tempdir().unwrap();
        let mut admin = AdminState::new(gs.clone());
        admin
            .account
            .configure(account_config(credentials.path(), issuer));
        if let Some(service) = imports(&gs, &admin) {
            admin = admin.with_imports(service);
        }
        let router = build_gateway_router_with_admin(gs.clone(), Some(admin.clone()), "/admin");
        Self {
            router,
            admin,
            gs,
            credentials,
            _registry: registry,
        }
    }

    fn write_credentials(&self, value: &Value) {
        std::fs::write(
            self.credentials.path().join("auth.json"),
            serde_json::to_vec(value).unwrap(),
        )
        .unwrap();
    }

    fn sign_in(&self, region: &str) {
        self.write_credentials(&json!({
            "region": region,
            "issuer": "https://issuer.example.test",
            "mcp_resource": "https://mcp.example.test/mcp",
            "client_id": meshy_dcc_cloud::OAUTH_CLIENT_ID,
            "access_token": "access-61b0d7",
            "refresh_token": "refresh-93c4e2",
            "token_type": "Bearer",
            "expires_at": meshy_dcc_cloud::token_store::now_unix_secs() + 3600,
            "generation": 1,
            "updated_at": 1,
            "user_id": "user-7f3a9c2e",
            "sign_in_id": "sign-in-58d1aa",
        }));
    }

    fn needs_reauth(&self) {
        self.write_credentials(&json!({
            "reauth_required": true,
            "region": "global",
            "generation": 2
        }));
    }

    fn credential_files(&self) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(self.credentials.path())
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let content = std::fs::read(entry.path()).unwrap_or_default();
                (entry.file_name().to_string_lossy().into_owned(), content)
            })
            .collect();
        files.sort();
        files
    }

    fn link_untouched(&self, name: &str) {
        let view = self.admin.account.view();
        assert!(!view.link_pending, "{name}: a sign-in was started");
        assert_eq!(view.link_error, None, "{name}");
    }
}

// ── The link ─────────────────────────────────────────────────────────────────

/// `region` is exactly `global` or `cn`, once. Anything else, or none, shows
/// that the link is not valid, with no button.
#[tokio::test]
async fn the_region_is_exactly_global_or_cn() {
    let gw = Gateway::new();
    for (query, region) in [
        ("region=global", "global"),
        ("region=cn", "cn"),
        // Other fields are not the page's business.
        ("utm_source=send&region=cn", "cn"),
    ] {
        let page = get(&gw.router, &format!("/connect?{query}"), FROM_WEBSITE).await;
        assert_eq!(page.status, StatusCode::OK, "{query}");
        assert!(
            page.body.contains(&format!(
                "<form method=\"post\" action=\"/connect/sign-in\">\
                 <input type=\"hidden\" name=\"region\" value=\"{region}\">"
            )),
            "{query}: {}",
            page.body
        );
        assert!(
            page.body
                .contains("<button type=\"submit\">Connect</button>"),
            "{query}"
        );
        page.assert_unframeable(query);
    }
    for uri in [
        "/connect",
        "/connect?",
        "/connect?region",
        "/connect?region=",
        "/connect?region=Global",
        "/connect?region=GLOBAL",
        "/connect?region=CN",
        "/connect?region=Cn",
        "/connect?region=%20global",
        "/connect?region=global%20",
        "/connect?region=global+",
        "/connect?region=us",
        "/connect?region=intl",
        "/connect?region=china",
        "/connect?region=xx",
        "/connect?Region=global",
        "/connect?region=global&region=cn",
        "/connect?region=global&region=global",
        "/connect?region=global&Region=cn",
        "/connect?REGION=cn&region=global",
    ] {
        let page = get(&gw.router, uri, FROM_WEBSITE).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{uri}");
        assert!(page.body.contains("This link is not valid"), "{uri}");
        assert!(!page.body.contains("<form"), "{uri}");
        assert!(!page.body.contains("<button"), "{uri}");
        page.assert_unframeable(uri);
    }
    gw.link_untouched("after the links");
}

/// Opening the page, whatever the account and the link, starts no sign-in,
/// writes no credentials and asks Meshy nothing.
#[tokio::test]
async fn opening_the_page_changes_nothing() {
    let asked = Arc::new(AtomicUsize::new(0));
    let counter = asked.clone();
    let (port, _stop) = spawn(Router::new().fallback(any(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        async { StatusCode::OK }
    })))
    .await;
    let gw = Gateway::build(Some(&format!("http://127.0.0.1:{port}")), |_, _| None);

    type Setup = fn(&Gateway);
    let states: [(&str, Setup); 3] = [
        ("signed out", |_| {}),
        ("signed in", |gw| gw.sign_in("cn")),
        ("sign-in no longer valid", Gateway::needs_reauth),
    ];
    for (name, setup) in states {
        setup(&gw);
        let before = gw.credential_files();
        for uri in [
            "/connect?region=global",
            "/connect?region=cn",
            "/connect?region=xx",
        ] {
            for language in ["en", "zh-CN", "ja", "ko"] {
                let mut headers = FROM_WEBSITE.to_vec();
                headers.push(("accept-language", language));
                let page = get(&gw.router, uri, &headers).await;
                assert!(
                    page.status.is_success() || page.status == 400,
                    "{name} {uri}"
                );
                assert!(!page.headers.contains_key(header::LOCATION), "{name} {uri}");
                gw.link_untouched(&format!("{name} {uri} {language}"));
            }
        }
        assert_eq!(gw.credential_files(), before, "{name}: credentials changed");
    }
    assert_eq!(asked.load(Ordering::SeqCst), 0, "Meshy was asked");
}

// ── Who may load the page ────────────────────────────────────────────────────

/// A program, the address typed in, a link on the gateway's own pages and
/// another site's top-level navigation load the page. A browser's other
/// requests do not, whatever site they come from: scripts, `no-cors`
/// requests, frames, requests whose Fetch Metadata is partial, repeated or
/// unknown. Every answer forbids framing.
#[tokio::test]
async fn another_site_reaches_the_page_only_by_navigating_to_it() {
    let gw = Gateway::new();
    let navigation = |site: &'static str, host: &'static str| {
        vec![
            ("host", host),
            ("sec-fetch-site", site),
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
        ]
    };
    let request = |site: &'static str, mode: &'static str, dest: &'static str| {
        vec![
            ("host", HOST),
            ("sec-fetch-site", site),
            ("sec-fetch-mode", mode),
            ("sec-fetch-dest", dest),
        ]
    };
    let with_origin = |mut headers: Vec<(&'static str, &'static str)>, origin: &'static str| {
        headers.push(("origin", origin));
        headers
    };
    let and = |mut headers: Vec<(&'static str, &'static str)>,
               name: &'static str,
               value: &'static str| {
        headers.push((name, value));
        headers
    };
    let loaded: Vec<(&str, Vec<(&str, &str)>)> = vec![
        ("a program", PROGRAM.to_vec()),
        ("the address typed in", navigation("none", HOST)),
        (
            "a link on the gateway's own page",
            navigation("same-origin", HOST),
        ),
        ("Meshy's website opening a tab", FROM_WEBSITE.to_vec()),
        (
            "the same at localhost",
            navigation("cross-site", "localhost:19765"),
        ),
        ("the same at [::1]", navigation("cross-site", "[::1]:19765")),
    ];
    for (name, headers) in loaded {
        let page = get(&gw.router, "/connect?region=global", &headers).await;
        assert_eq!(page.status, StatusCode::OK, "{name}: {}", page.body);
        page.assert_unframeable(name);
    }
    let refused: Vec<(&str, Vec<(&str, &str)>)> = vec![
        (
            "another site's fetch",
            with_origin(
                request("cross-site", "cors", "empty"),
                "https://evil.example",
            ),
        ),
        (
            "Meshy's website's fetch",
            with_origin(
                request("cross-site", "cors", "empty"),
                "https://www.meshy.ai",
            ),
        ),
        (
            "another site's no-cors request",
            request("cross-site", "no-cors", "empty"),
        ),
        (
            "another site's image",
            request("cross-site", "no-cors", "image"),
        ),
        (
            "another site's script tag",
            request("cross-site", "no-cors", "script"),
        ),
        (
            "another site's iframe",
            request("cross-site", "navigate", "iframe"),
        ),
        (
            "another site's frame",
            request("cross-site", "navigate", "frame"),
        ),
        (
            "another site's object",
            request("cross-site", "navigate", "object"),
        ),
        (
            "another site's embed",
            request("cross-site", "navigate", "embed"),
        ),
        (
            "a navigation without a destination",
            vec![
                ("host", HOST),
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-mode", "navigate"),
            ],
        ),
        (
            "a page on another port's fetch",
            with_origin(
                request("same-site", "cors", "empty"),
                "http://127.0.0.1:5173",
            ),
        ),
        (
            "a page on another port's frame",
            request("same-site", "navigate", "iframe"),
        ),
        (
            "an unknown fetch site",
            request("elsewhere", "no-cors", "empty"),
        ),
        (
            "an unknown fetch site's navigation",
            request("elsewhere", "navigate", "document"),
        ),
        (
            "a fetch site that is not text",
            request("cross-sit\u{e9}", "navigate", "document"),
        ),
        // Typed in, or with no site at all, a browser still only navigates.
        (
            "the address typed into a frame",
            request("none", "navigate", "iframe"),
        ),
        (
            "a no-cors request from no site",
            request("none", "no-cors", "empty"),
        ),
        (
            "the gateway's own script",
            request("same-origin", "cors", "empty"),
        ),
        (
            "the gateway's own frame",
            request("same-origin", "navigate", "iframe"),
        ),
        (
            "a frame without a fetch site",
            and(PROGRAM.to_vec(), "sec-fetch-dest", "iframe"),
        ),
        (
            "a no-cors request without a fetch site",
            and(PROGRAM.to_vec(), "sec-fetch-mode", "no-cors"),
        ),
        (
            "a navigation without a fetch site",
            and(
                and(PROGRAM.to_vec(), "sec-fetch-mode", "navigate"),
                "sec-fetch-dest",
                "document",
            ),
        ),
        // Repeated Fetch Metadata is not a browser's.
        (
            "two fetch sites",
            and(
                navigation("same-origin", HOST),
                "sec-fetch-site",
                "cross-site",
            ),
        ),
        (
            "two fetch modes",
            and(FROM_WEBSITE.to_vec(), "sec-fetch-mode", "no-cors"),
        ),
        (
            "two destinations",
            and(FROM_WEBSITE.to_vec(), "sec-fetch-dest", "iframe"),
        ),
    ];
    for (name, headers) in refused {
        let page = get(&gw.router, "/connect?region=global", &headers).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{name}: {}", page.body);
        assert_eq!(page.error(), "origin_not_allowed", "{name}");
        page.assert_unframeable(name);
    }
    gw.link_untouched("after the requests");
}

/// The page and its buttons are served to loopback peers only, named
/// `127.0.0.1`, `localhost` or `[::1]`: not to the LAN, not under a name a
/// page may have rebound to this computer, and not under other names the
/// gateway's own guard accepts.
#[tokio::test]
async fn the_page_is_for_this_computer_only() {
    let gw = Gateway::new();
    let remote = SocketAddr::from(([192, 168, 1, 20], 49152));
    let page = send(
        &gw.router,
        Method::GET,
        "/connect?region=global",
        FROM_WEBSITE,
        "",
        remote,
    )
    .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert_eq!(page.error(), "local_only");
    page.assert_unframeable("remote peer");

    for host in [
        "evil.example:19765",
        "192.168.1.20:19765",
        "app.localhost:19765",
        "127.0.0.2:19765",
        "127.0.0.1",
    ] {
        for (name, headers) in [
            (
                "same-origin",
                vec![("host", host), ("sec-fetch-site", "same-origin")],
            ),
            ("a program", vec![("host", host)]),
        ] {
            let page = get(&gw.router, "/connect?region=global", &headers).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{host} {name}");
            assert_eq!(page.error(), "host_not_allowed", "{host} {name}");
            page.assert_unframeable(host);
        }
        let origin = format!("http://{host}");
        let form = [
            ("host", host),
            ("origin", origin.as_str()),
            ("sec-fetch-site", "same-origin"),
        ];
        for button in ["/connect/sign-in", "/connect/imports/job-1/cancel"] {
            let answer = post_form(&gw.router, button, &form, "region=global").await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{host} {button}");
            assert_eq!(answer.error(), "host_not_allowed", "{host} {button}");
            answer.assert_unframeable(host);
        }
    }
    let page = get(&gw.router, "/connect?region=global", &[]).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "no Host");
    page.assert_unframeable("no Host");
    let answer = send(
        &gw.router,
        Method::POST,
        "/connect/sign-in",
        OWN_FORM,
        "region=global",
        remote,
    )
    .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "remote button");
    assert_eq!(answer.error(), "local_only");
    answer.assert_unframeable("remote button");
    gw.link_untouched("after the requests");
}

/// A request that names its host twice is refused, whichever name comes
/// first: the page does not guess which one was meant.
#[tokio::test]
async fn a_request_that_names_two_hosts_is_refused() {
    let gw = Gateway::new();
    for (first, second) in [(HOST, "evil.example:19765"), ("evil.example:19765", HOST)] {
        let name = format!("{first} then {second}");
        let page = get(
            &gw.router,
            "/connect?region=global",
            &[("host", first), ("host", second)],
        )
        .await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{name}");
        assert_eq!(page.error(), "host_not_allowed", "{name}");
        page.assert_unframeable(&name);
        let form = [&[("host", first), ("host", second)], &OWN_FORM[1..]].concat();
        for button in ["/connect/sign-in", "/connect/imports/job-1/cancel"] {
            let answer = post_form(&gw.router, button, &form, "region=global").await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{name} {button}");
            assert_eq!(answer.error(), "host_not_allowed", "{name} {button}");
            answer.assert_unframeable(&name);
        }
    }
    gw.link_untouched("after the requests");
}

/// A management page configured at the connect page's path keeps that path,
/// and the gateway still starts: the connect page is left out instead.
#[tokio::test]
async fn a_management_page_at_the_connect_path_keeps_it() {
    for admin_path in ["/connect", "/connect/", "/connect/ui"] {
        let registry = tempfile::tempdir().unwrap();
        let gs = gateway_state(registry.path());
        let admin = AdminState::new(gs.clone());
        let router = build_gateway_router_with_admin(gs, Some(admin), admin_path);
        let base = admin_path.trim_end_matches('/');
        let health = get(&router, &format!("{base}/api/health"), PROGRAM).await;
        assert_eq!(health.status, StatusCode::OK, "{admin_path}");
        let root = get(&router, "/", PROGRAM).await;
        assert_eq!(root.location(), base, "{admin_path}");
        // Only the connect page's answers carry its framing headers.
        let button = post_form(&router, "/connect/sign-in", OWN_FORM, "region=global").await;
        assert!(
            !button.headers.contains_key(header::X_FRAME_OPTIONS),
            "{admin_path}"
        );
    }
}

/// A gateway without the management page serves no connect page, and its
/// origin guard checks `/connect` as any other path.
#[tokio::test]
async fn without_the_page_the_connect_path_stays_behind_the_origin_guard() {
    let registry = tempfile::tempdir().unwrap();
    let router = build_gateway_router_with_admin(gateway_state(registry.path()), None, "/admin");
    let rebound = [
        ("host", "evil.example:19765"),
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-dest", "document"),
    ];
    // The origin guard's answer; the page's would be `host_not_allowed`.
    let answer = get(&router, "/connect?region=global", &rebound).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(answer.error(), "origin_not_allowed");
    // Cross-site requests without an allowed Origin are also refused by the
    // gateway-wide origin guard when the connect page is not mounted.
    let answer = get(&router, "/connect?region=global", FROM_WEBSITE).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(answer.error(), "origin_not_allowed");
    // A program or typed-in navigation reaches the fallback and gets 404.
    let answer = get(&router, "/connect?region=global", PROGRAM).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    let typed_in = [
        ("host", HOST),
        ("sec-fetch-site", "none"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-dest", "document"),
    ];
    let answer = get(&router, "/connect?region=global", &typed_in).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
}

/// No answer of the page or its buttons can be framed or read by another
/// page, however it is asked and however it is refused: preflights, another
/// page on this computer, a rebound name, a wrong method, a form too large,
/// a path the page does not have. The page is a navigation and its buttons
/// are forms: neither answers CORS.
#[tokio::test]
async fn no_answer_of_the_page_can_be_framed_or_read_by_another_page() {
    let gw = Gateway::new();
    let page = "/connect?region=global";
    let sign_in = "/connect/sign-in";
    let cancel = "/connect/imports/job-1/cancel";
    let closed = |answer: &Answer, name: &str| {
        let cors: Vec<_> = answer
            .headers
            .keys()
            .filter(|key| key.as_str().starts_with("access-control-"))
            .collect();
        assert!(cors.is_empty(), "{name}: {cors:?}");
        answer.assert_unframeable(name);
    };

    // A page on another port of this computer is refused without CORS headers.
    let other_page = [
        ("host", HOST),
        ("origin", "http://127.0.0.1:5173"),
        ("sec-fetch-site", "same-site"),
        ("sec-fetch-mode", "cors"),
        ("sec-fetch-dest", "empty"),
        ("content-type", "application/x-www-form-urlencoded"),
    ];
    let preflight = [
        &other_page[..5],
        &[
            ("access-control-request-method", "POST"),
            ("access-control-request-headers", "content-type"),
        ],
    ]
    .concat();
    for (uri, status) in [
        (page, 405),
        (sign_in, 405),
        (cancel, 405),
        ("/connect/imports/job-1", 404),
    ] {
        let answer = send(
            &gw.router,
            Method::OPTIONS,
            uri,
            &preflight,
            "",
            local_peer(),
        )
        .await;
        assert_eq!(answer.status.as_u16(), status, "preflight {uri}");
        closed(&answer, uri);
    }
    for (method, uri) in [
        (Method::GET, page),
        (Method::POST, sign_in),
        (Method::POST, cancel),
    ] {
        let answer = send(
            &gw.router,
            method,
            uri,
            &other_page,
            "region=global",
            local_peer(),
        )
        .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(answer.error(), "origin_not_allowed", "{uri}");
        closed(&answer, uri);
    }

    // A page that rebound a name of its own to this computer.
    let rebound = [
        ("host", "evil.example:19765"),
        ("origin", "http://evil.example:19765"),
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-dest", "document"),
        ("content-type", "application/x-www-form-urlencoded"),
    ];
    for (method, uri) in [
        (Method::GET, page),
        (Method::POST, sign_in),
        (Method::POST, cancel),
        (Method::GET, "/connect/elsewhere"),
    ] {
        let answer = send(
            &gw.router,
            method,
            uri,
            &rebound,
            "region=global",
            local_peer(),
        )
        .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(answer.error(), "host_not_allowed", "{uri}");
        closed(&answer, uri);
    }

    // Answers to the page's own requests, the wrong ones included.
    let too_large = format!("region=global&padding={}", "x".repeat(2048));
    for (name, method, uri, headers, body, status) in [
        ("page", Method::GET, page, FROM_WEBSITE, "", 200),
        ("head", Method::HEAD, page, FROM_WEBSITE, "", 200),
        (
            "other path",
            Method::GET,
            "/connect/elsewhere",
            FROM_WEBSITE,
            "",
            404,
        ),
        ("slash", Method::GET, "/connect/", FROM_WEBSITE, "", 404),
        ("delete", Method::DELETE, page, FROM_WEBSITE, "", 405),
        ("put", Method::PUT, sign_in, OWN_FORM, "region=global", 405),
        (
            "too large",
            Method::POST,
            sign_in,
            OWN_FORM,
            &too_large,
            413,
        ),
        (
            "not waiting",
            Method::POST,
            cancel,
            OWN_FORM,
            "region=global",
            409,
        ),
        (
            "sign-in",
            Method::POST,
            sign_in,
            OWN_FORM,
            "region=global",
            303,
        ),
    ] {
        let answer = send(&gw.router, method, uri, headers, body, local_peer()).await;
        assert_eq!(answer.status.as_u16(), status, "{name}: {}", answer.body);
        closed(&answer, name);
    }
    gw.admin.account.cancel_link();
}

// ── The buttons ──────────────────────────────────────────────────────────────

/// The sign-in button starts a sign-in at the region the form names and goes
/// on to that region's authorization page. Only the gateway's own page (or
/// a program) can press it: not Meshy's website, another site, or another
/// page on this computer.
#[tokio::test]
async fn only_the_gateways_own_page_starts_a_sign_in() {
    let gw = Gateway::build(None, |_, _| None);
    for (region, site) in [("global", "www.meshy.ai"), ("cn", "meshy.cn")] {
        let answer = post_form(
            &gw.router,
            "/connect/sign-in",
            OWN_FORM,
            &format!("region={region}"),
        )
        .await;
        assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
        answer.assert_unframeable(region);
        let url = url::Url::parse(answer.location()).unwrap();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some(site));
        assert_eq!(url.path(), "/oauth/authorize");
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["client_id"], "meshy-dcc");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["state"].len(), 43);
        assert!(
            query["redirect_uri"].starts_with("http://127.0.0.1:")
                && query["redirect_uri"].ends_with("/callback"),
            "{}",
            query["redirect_uri"]
        );
        let view = gw.admin.account.view();
        assert!(view.link_pending);
    }
    gw.admin.account.cancel_link();

    let cross_site_form = |origin: &'static str, site: &'static str| {
        vec![
            ("host", HOST),
            ("origin", origin),
            ("sec-fetch-site", site),
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
            ("content-type", "application/x-www-form-urlencoded"),
        ]
    };
    for (name, headers) in [
        (
            "Meshy's website",
            cross_site_form("https://www.meshy.ai", "cross-site"),
        ),
        (
            "another site",
            cross_site_form("https://evil.example", "cross-site"),
        ),
        (
            "a page at localhost",
            cross_site_form("http://localhost:3000", "cross-site"),
        ),
        (
            "a page on another port",
            cross_site_form("http://127.0.0.1:5173", "same-site"),
        ),
        ("an opaque origin", cross_site_form("null", "cross-site")),
        (
            "a browser without Origin",
            vec![
                ("host", HOST),
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-mode", "navigate"),
            ],
        ),
        // The page's own `Origin`, but not the page's own request.
        (
            "another site's request with this page's origin",
            cross_site_form(OWN_ORIGIN, "cross-site"),
        ),
        (
            "two fetch sites",
            [OWN_FORM, &[("sec-fetch-site", "cross-site")][..]].concat(),
        ),
        (
            "a fetch site that is not text",
            cross_site_form(OWN_ORIGIN, "same-orig\u{ee}n"),
        ),
    ] {
        let answer = post_form(&gw.router, "/connect/sign-in", &headers, "region=global").await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{name}");
        assert_eq!(answer.error(), "origin_not_allowed", "{name}");
        assert!(!answer.headers.contains_key(header::LOCATION), "{name}");
        answer.assert_unframeable(name);
        gw.link_untouched(name);
    }

    // The form's region is as strict as the link's.
    for form in [
        "",
        "region=Global",
        "region=CN",
        "region=xx",
        "region=global&region=cn",
        "region=global&Region=cn",
        "{\"region\":\"global\"}",
    ] {
        let answer = post_form(&gw.router, "/connect/sign-in", OWN_FORM, form).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{form}");
        assert!(answer.body.contains("This link is not valid"), "{form}");
        gw.link_untouched(form);
    }

    // A program may, like the management page's own sign-in route.
    let answer = post_form(&gw.router, "/connect/sign-in", PROGRAM, "region=global").await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    assert!(gw.admin.account.view().link_pending);
    gw.admin.account.cancel_link();

    // The page takes `GET` only; the button `POST` only.
    let answer = post_form(&gw.router, "/connect?region=global", OWN_FORM, "").await;
    assert_eq!(answer.status, StatusCode::METHOD_NOT_ALLOWED);
    answer.assert_unframeable("POST to the page");
    let answer = get(&gw.router, "/connect/sign-in", OWN_FORM).await;
    assert_eq!(answer.status, StatusCode::METHOD_NOT_ALLOWED);
    answer.assert_unframeable("GET of the button");
    gw.link_untouched("after the wrong methods");
}

/// A sign-in whose authorization page cannot be named is not left waiting:
/// nobody could finish it, and it would keep its callback listener and an
/// idle gateway up.
#[tokio::test]
async fn a_sign_in_that_cannot_start_leaves_nothing_waiting() {
    let gw = Gateway::build(Some("not an address"), |_, _| None);
    let answer = post_form(&gw.router, "/connect/sign-in", OWN_FORM, "region=global").await;
    assert_eq!(
        answer.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        answer.body
    );
    assert!(
        answer
            .body
            .contains(page::texts(PageLanguage::En).failed_title),
        "{}",
        answer.body
    );
    assert!(!answer.headers.contains_key(header::LOCATION));
    answer.assert_unframeable("failed");
    assert!(!gw.admin.account.view().link_pending);
    assert!(!gw.admin.account.link_pending());
}

/// A sign-in another surface started (the management page, the website)
/// stays when the page's button fails: the button closes only a sign-in it
/// started itself. The user may be on Meshy's authorization page for it.
#[tokio::test]
async fn a_failed_sign_in_leaves_another_surfaces_sign_in_waiting() {
    let gw = Gateway::new();
    let theirs = gw.admin.account.start_link(Region::Global).await.unwrap();
    assert!(!theirs.reused);
    // From now on, no authorization page can be named.
    gw.admin.account.configure(account_config(
        gw.credentials.path(),
        Some("not an address"),
    ));

    let answer = post_form(&gw.router, "/connect/sign-in", OWN_FORM, "region=global").await;
    assert_eq!(
        answer.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        answer.body
    );
    assert!(gw.admin.account.link_pending(), "their sign-in was closed");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    assert!(
        client.get(&theirs.params.redirect_uri).send().await.is_ok(),
        "their callback listener was closed"
    );
    gw.admin.account.cancel_link();
}

// ── What the page shows ──────────────────────────────────────────────────────

/// The imports waiting for an account in the tests below.
fn waiting_imports() -> Vec<AwaitingImport> {
    let import = |job: &str, dcc: &str, name: Option<&str>, issue: &str| AwaitingImport {
        job_id: job.to_string(),
        dcc_type: dcc.to_string(),
        name: name.map(str::to_string),
        account_issue: issue.to_string(),
    };
    vec![
        import("job-0001", "blender", Some("Hero"), "account_not_linked"),
        import(
            "job-0002",
            "maya",
            Some("<i>Robot & 'Co'"),
            "account_mismatch",
        ),
        import("job-0003", "houdini", None, "account_reauth_required"),
        import("job-0004", "blender", Some("Tree"), "some_future_issue"),
    ]
}

fn view(state: AccountState, region: Option<Region>) -> AccountView {
    AccountView {
        state,
        region,
        link_pending: false,
        link_error: None,
    }
}

/// Compare `actual` with the golden page `name`, or rewrite it when
/// `UPDATE_CONNECT_PAGE` is set.
fn assert_golden(name: &str, actual: &str) {
    let path = Path::new(GOLDEN_DIR).join(name);
    if std::env::var_os("UPDATE_CONNECT_PAGE").is_some() {
        std::fs::create_dir_all(GOLDEN_DIR).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{}: {err}; run with UPDATE_CONNECT_PAGE=1", path.display()));
    assert_eq!(
        actual, expected,
        "the page {name} changed; run with UPDATE_CONNECT_PAGE=1 to accept it"
    );
}

/// The text between the tags of `html`'s body, without the style sheet.
fn text_nodes(html: &str) -> Vec<String> {
    let body = html.split("</style>").nth(1).unwrap_or(html);
    body.split('<')
        .filter_map(|chunk| chunk.split_once('>').map(|(_, text)| text.trim()))
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .collect()
}

/// The page in each language, signed in, with waiting imports, and the
/// pages for a link that is not valid and a sign-in that could not start:
/// golden, so any word or element added to them shows up here.
#[test]
fn the_page_matches_its_golden_copy_in_each_language() {
    for language in PageLanguage::ALL {
        let html = page::connect(
            language,
            Region::Global,
            &view(AccountState::SignedIn, Some(Region::Global)),
            &waiting_imports(),
            false,
        );
        assert_golden(&format!("connect-{}.html", language.tag()), &html);
        assert_golden(
            &format!("invalid-link-{}.html", language.tag()),
            &page::invalid_link(language),
        );
        assert_golden(
            &format!("sign-in-failed-{}.html", language.tag()),
            &page::sign_in_failed(language, Region::Global),
        );
    }
}

/// The page in each account state: golden too, so a change to how one state
/// looks shows up here.
#[test]
fn each_account_state_matches_its_golden_copy() {
    let en = PageLanguage::En;
    for (name, html) in [
        (
            "connect-signed-out-en.html",
            page::connect(
                en,
                Region::Global,
                &view(AccountState::SignedOut, None),
                &[],
                false,
            ),
        ),
        (
            "connect-reauth-en.html",
            page::connect(
                en,
                Region::Cn,
                &view(AccountState::ReauthRequired, Some(Region::Cn)),
                &[],
                false,
            ),
        ),
        (
            "connect-not-cancelled-en.html",
            page::connect(
                en,
                Region::Cn,
                &view(AccountState::SignedIn, Some(Region::Cn)),
                &waiting_imports()[..1],
                true,
            ),
        ),
    ] {
        assert_golden(name, &html);
    }
}

/// Every page the connect page can show, in `language`: each account state
/// for each region, with and without waiting imports and the note that a
/// cancel came too late, and the pages for a link that is not valid and a
/// sign-in that could not start.
fn every_page(language: PageLanguage) -> Vec<String> {
    let states = [
        view(AccountState::SignedOut, None),
        view(AccountState::SignedIn, Some(Region::Global)),
        view(AccountState::SignedIn, Some(Region::Cn)),
        view(AccountState::ReauthRequired, Some(Region::Cn)),
    ];
    let mut pages = vec![
        page::invalid_link(language),
        page::sign_in_failed(language, Region::Global),
        page::sign_in_failed(language, Region::Cn),
    ];
    for state in &states {
        for region in [Region::Global, Region::Cn] {
            pages.push(page::connect(language, region, state, &[], false));
            pages.push(page::connect(language, region, state, &[], true));
            pages.push(page::connect(
                language,
                region,
                state,
                &waiting_imports(),
                false,
            ));
        }
    }
    pages
}

/// The page works offline and under its policy: its one style sheet is in
/// the page, its logo is drawn in the page, and it names nothing to load:
/// no font, image, style sheet, script, frame or address elsewhere.
#[test]
fn the_page_loads_nothing_from_elsewhere() {
    for language in PageLanguage::ALL {
        for html in every_page(language) {
            for needle in [
                "://",
                "url(",
                "@import",
                "@font-face",
                "<link",
                "<img",
                "<image",
                "<use",
                "<script",
                "<iframe",
                "<object",
                "<embed",
                "src=",
                "srcset=",
                "xlink:",
                " style=",
            ] {
                assert!(!html.contains(needle), "{needle} in {html}");
            }
            assert_eq!(html.matches("<style>").count(), 1, "{html}");
            assert!(
                html.find("<style>") < html.find("</head>"),
                "the style sheet is not in the head: {html}"
            );
        }
    }
}

/// Every page has a dark and a light scheme: dark first, and the light
/// values of the shared tokens and of the page's own colours when the
/// system asks for light.
#[test]
fn every_page_has_a_dark_and_a_light_scheme() {
    for language in PageLanguage::ALL {
        for html in every_page(language) {
            let dark = html.find(":root{color-scheme:dark;").expect("dark");
            let light = html
                .find("@media (prefers-color-scheme:light){:root{color-scheme:light;")
                .expect("light");
            assert!(dark < light, "{html}");
            assert!(
                html.contains(
                    "@media (prefers-color-scheme:light){:root{--warning-text:var(--label-base);"
                ),
                "{html}"
            );
        }
    }
}

/// The card's symbol: a plug on the connect page, a red cross when the
/// link is not valid or the sign-in could not start.
const CONNECT_SYMBOL: &str = "<div class=\"symbol connect\">";
const ERROR_SYMBOL: &str = "<div class=\"symbol error\">";

/// Each state shows what it needs and nothing twice: the symbol, the
/// account state when there is one to tell (a signed-out page has none, its
/// title says it), the button that connects at the link's region, each
/// waiting import with its application, why it waits only when it came
/// from another account, its cancel button, and the note that a cancel
/// came too late. The forms are the page's own, unchanged.
#[test]
fn each_state_shows_the_elements_it_needs() {
    for language in PageLanguage::ALL {
        let t = page::texts(language);
        for region in [Region::Global, Region::Cn] {
            let r = region.as_str();
            let connect_form = format!(
                "<form method=\"post\" action=\"/connect/sign-in\">\
                 <input type=\"hidden\" name=\"region\" value=\"{r}\">\
                 <button type=\"submit\">{}</button></form>",
                t.connect
            );
            for (state, status) in [
                (view(AccountState::SignedOut, None), None),
                (
                    view(AccountState::SignedIn, Some(Region::Global)),
                    Some(format!(
                        "<p class=\"status signed-in\">{} <span>{}</span></p>",
                        t.signed_in_global, t.replaces
                    )),
                ),
                (
                    view(AccountState::SignedIn, Some(Region::Cn)),
                    Some(format!(
                        "<p class=\"status signed-in\">{} <span>{}</span></p>",
                        t.signed_in_cn, t.replaces
                    )),
                ),
                (
                    view(AccountState::ReauthRequired, Some(Region::Global)),
                    Some(format!("<p class=\"status reauth\">{}</p>", t.reauth)),
                ),
            ] {
                let html = page::connect(language, region, &state, &[], false);
                assert!(html.contains(&format!("<h1>{}</h1>", t.title)), "{html}");
                assert!(html.contains(CONNECT_SYMBOL), "{html}");
                match &status {
                    Some(status) => assert!(html.contains(status), "{html}"),
                    None => assert!(!html.contains("class=\"status"), "{html}"),
                }
                assert_eq!(
                    html.matches(t.replaces).count(),
                    usize::from(state.state == AccountState::SignedIn),
                    "{html}"
                );
                assert!(!html.contains("<p class=\"lead\">"), "{html}");
                assert!(html.contains(&connect_form), "{html}");
                assert!(!html.contains("<ul>"), "{html}");
                assert!(!html.contains(t.not_cancelled), "{html}");

                let html = page::connect(language, region, &state, &waiting_imports(), true);
                assert!(html.contains(&connect_form), "{html}");
                let note = html.find(t.not_cancelled).expect("the note");
                assert!(
                    html[..note].ends_with("role=\"status\">"),
                    "the note is not announced: {html}"
                );
                assert!(note < html.find(&connect_form).unwrap(), "{html}");
                if let Some(status) = &status {
                    assert!(note < html.find(status.as_str()).unwrap(), "{html}");
                }
                assert!(html.contains(&format!("<h2>{}</h2>", t.waiting)), "{html}");
                assert_eq!(html.matches("<li>").count(), 4, "{html}");
                assert_eq!(html.matches(t.mismatch).count(), 1, "{html}");
                for (job, name, line) in [
                    ("job-0001", "Hero", "Blender".to_string()),
                    (
                        "job-0002",
                        "&lt;i&gt;Robot &amp; &#39;Co&#39;",
                        format!("Maya · {}", t.mismatch),
                    ),
                    ("job-0003", t.unnamed, "Houdini".to_string()),
                    ("job-0004", "Tree", "Blender".to_string()),
                ] {
                    assert!(
                        html.contains(&format!("<strong>{name}</strong><span>{line}</span>")),
                        "{line}: {html}"
                    );
                    assert!(
                        html.contains(&format!(
                            "<form method=\"post\" action=\"/connect/imports/{job}/cancel\">\
                             <input type=\"hidden\" name=\"region\" value=\"{r}\">\
                             <button type=\"submit\" class=\"secondary\">{}</button></form>",
                            t.cancel
                        )),
                        "{job}: {html}"
                    );
                }
            }

            let failed = page::sign_in_failed(language, region);
            assert!(failed.contains(&format!("<h1>{}</h1>", t.failed_title)));
            assert!(failed.contains(ERROR_SYMBOL), "{failed}");
            assert!(failed.contains(&format!("<p class=\"lead\">{}</p>", t.failed_body)));
            assert!(failed.contains(&format!(
                "<a class=\"button\" href=\"/connect?region={r}\">{}</a>",
                t.back
            )));
            assert!(!failed.contains("<form"), "{failed}");
        }

        let invalid = page::invalid_link(language);
        assert!(invalid.contains(&format!("<h1>{}</h1>", t.invalid_title)));
        assert!(invalid.contains(ERROR_SYMBOL), "{invalid}");
        assert!(invalid.contains(&format!("<p class=\"lead\">{}</p>", t.invalid_body)));
        assert!(!invalid.contains("<form"), "{invalid}");
        assert!(!invalid.contains("<button"), "{invalid}");
        assert!(!invalid.contains("href="), "{invalid}");
    }
}

/// Every page the gateway answers keeps the page's policy exactly: nothing
/// may load but the page's own style sheet, no page may frame it, and none
/// is cached.
#[tokio::test]
async fn every_page_answer_keeps_its_security_headers() {
    let gw = Gateway::new();
    let failing = Gateway::build(Some("not an address"), |_, _| None);
    for (name, answer, status) in [
        (
            "page",
            get(&gw.router, "/connect?region=global", FROM_WEBSITE).await,
            200,
        ),
        (
            "cn",
            get(&gw.router, "/connect?region=cn", FROM_WEBSITE).await,
            200,
        ),
        (
            "invalid",
            get(&gw.router, "/connect?region=xx", FROM_WEBSITE).await,
            400,
        ),
        (
            "not waiting",
            post_form(
                &gw.router,
                "/connect/imports/job-1/cancel",
                OWN_FORM,
                "region=global",
            )
            .await,
            409,
        ),
        (
            "failed",
            post_form(
                &failing.router,
                "/connect/sign-in",
                OWN_FORM,
                "region=global",
            )
            .await,
            500,
        ),
    ] {
        assert_eq!(answer.status.as_u16(), status, "{name}: {}", answer.body);
        for (header, value) in [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; \
                 frame-ancestors 'none'",
            ),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "same-origin"),
            (header::CACHE_CONTROL, "no-store"),
        ] {
            let values: Vec<_> = answer.headers.get_all(&header).iter().collect();
            assert_eq!(values, [value], "{name}: {header}");
        }
    }
    assert!(!failing.admin.account.link_pending());
}

/// Every text on the page, in every state and language, is the page's own
/// wording in that language, a waiting import's name (escaped) or its
/// application: no script, no external resource, no link but back to the
/// page.
#[test]
fn the_page_shows_its_own_wording_only() {
    for language in PageLanguage::ALL {
        let t = page::texts(language);
        let mut allowed: HashSet<String> = [
            t.title,
            t.signed_in_global,
            t.signed_in_cn,
            t.reauth,
            t.replaces,
            t.connect,
            t.waiting,
            t.unnamed,
            t.cancel,
            t.not_cancelled,
            t.invalid_title,
            t.invalid_body,
            t.failed_title,
            t.failed_body,
            t.back,
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        for title in [t.title, t.invalid_title, t.failed_title] {
            allowed.insert(format!("{title} · Meshy DCC"));
        }
        for application in ["Blender", "Maya", "Houdini"] {
            allowed.insert(application.to_string());
            allowed.insert(format!("{application} · {}", t.mismatch));
        }
        allowed.extend(["Hero", "&lt;i&gt;Robot &amp; &#39;Co&#39;", "Tree"].map(str::to_string));

        for html in every_page(language) {
            for text in text_nodes(&html) {
                assert!(allowed.contains(&text), "{language:?}: {text:?} in {html}");
            }
            assert!(!html.contains("<script"), "{html}");
            assert!(!html.contains("src="), "{html}");
            assert!(!html.contains("<i>"), "{html}");
            for (i, _) in html.match_indices("href=") {
                assert!(html[i..].starts_with("href=\"/connect?region="), "{html}");
            }
            for (i, _) in html.match_indices("action=") {
                assert!(html[i..].starts_with("action=\"/connect/"), "{html}");
            }
        }
    }
}

/// The page says whether this computer is connected, where, and that
/// connecting replaces the current sign-in; it never shows who is signed in
/// or anything from the credential file.
#[tokio::test]
async fn the_page_shows_the_account_state_but_no_account_details() {
    let gw = Gateway::new();
    let page = get(&gw.router, "/connect?region=global", FROM_WEBSITE).await;
    assert!(!page.body.contains("class=\"status"));
    assert!(!page.body.contains(page::texts(PageLanguage::En).replaces));

    gw.sign_in("cn");
    let page = get(&gw.router, "/connect?region=global", FROM_WEBSITE).await;
    assert!(
        page.body
            .contains(page::texts(PageLanguage::En).signed_in_cn)
    );
    assert!(page.body.contains(page::texts(PageLanguage::En).replaces));
    for secret in [
        "user-7f3a9c2e",
        "sign-in-58d1aa",
        "access-61b0d7",
        "refresh-93c4e2",
        "issuer.example.test",
        "mcp.example.test",
    ] {
        assert!(!page.body.contains(secret), "{secret}");
    }

    gw.needs_reauth();
    let page = get(&gw.router, "/connect?region=cn", FROM_WEBSITE).await;
    assert!(page.body.contains(page::texts(PageLanguage::En).reauth));
    assert!(!page.body.contains(page::texts(PageLanguage::En).replaces));
}

/// The page comes in the browser's language: the management page's four,
/// English otherwise.
#[tokio::test]
async fn the_page_speaks_the_browsers_language() {
    let gw = Gateway::new();
    for (accept, language) in [
        ("zh-CN,zh;q=0.9,en;q=0.8", PageLanguage::ZhCn),
        ("ja-JP", PageLanguage::Ja),
        ("ko-KR,ko;q=0.9", PageLanguage::Ko),
        ("en-GB", PageLanguage::En),
        ("fr-FR,de;q=0.8", PageLanguage::En),
    ] {
        let mut headers = FROM_WEBSITE.to_vec();
        headers.push(("accept-language", accept));
        let t = page::texts(language);
        let page = get(&gw.router, "/connect?region=global", &headers).await;
        assert_eq!(page.status, StatusCode::OK, "{accept}");
        assert_eq!(page.headers[header::CONTENT_LANGUAGE], language.tag());
        assert!(
            page.headers
                .get_all(header::VARY)
                .iter()
                .any(|value| value.to_str().unwrap().contains("Accept-Language")),
            "{accept}"
        );
        assert!(
            page.body
                .contains(&format!("<html lang=\"{}\">", language.tag())),
            "{accept}"
        );
        assert!(page.body.contains(t.title), "{accept}");
        assert!(page.body.contains(t.connect), "{accept}");
        let invalid = get(&gw.router, "/connect?region=xx", &headers).await;
        assert!(invalid.body.contains(t.invalid_title), "{accept}");
    }
}

// ── Imports waiting for an account ───────────────────────────────────────────

/// A stand-in for Meshy: the token endpoint signs in, and the redeem
/// endpoint hands over the fixture's model, recording when it was asked.
struct Meshy {
    url: String,
    redeems: Arc<Mutex<Vec<Instant>>>,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Meshy {
    async fn start(fx: &ContractFixture) -> Self {
        Self::serve(fx, true).await
    }

    /// Meshy that is still preparing the model at every redeem.
    async fn preparing(fx: &ContractFixture) -> Self {
        Self::serve(fx, false).await
    }

    async fn serve(fx: &ContractFixture, ready: bool) -> Self {
        #[derive(Clone)]
        struct Script {
            model: String,
            ready: bool,
            redeems: Arc<Mutex<Vec<Instant>>>,
        }
        async fn token() -> axum::Json<Value> {
            axum::Json(json!({
                "access_token": "access-1",
                "refresh_token": "refresh-1",
                "token_type": "Bearer",
                "expires_in": 3600,
                "user_id": "user-1"
            }))
        }
        async fn redeem(State(script): State<Script>, _body: Bytes) -> axum::Json<Value> {
            script.redeems.lock().push(Instant::now());
            if !script.ready {
                return axum::Json(json!({"status": "preparing", "retry_after_ms": 60_000}));
            }
            axum::Json(json!({
                "status": "ready",
                "url": script.model,
                "format": "glb",
                "animation": false,
                "file_name": "model.glb",
                "url_expires_at": "2026-12-08T12:00:00Z"
            }))
        }
        let redeems = Arc::new(Mutex::new(Vec::new()));
        let (port, stop) = spawn(
            Router::new()
                .route("/openapi/oauth/token", post(token))
                .route(REDEEM_PATH, post(redeem))
                .with_state(Script {
                    model: fx.cdn_url("/hero.glb"),
                    ready,
                    redeems: redeems.clone(),
                }),
        )
        .await;
        Self {
            url: format!("http://127.0.0.1:{port}"),
            redeems,
            _stop: stop,
        }
    }
}

/// Press the page's button and come back from Meshy's authorization page as
/// the browser would, in `accept_language`. Returns the callback page and
/// when it answered.
async fn sign_in_from_the_page(
    gw: &Gateway,
    meshy: &Meshy,
    accept_language: &str,
) -> (String, Instant) {
    let answer = post_form(&gw.router, "/connect/sign-in", OWN_FORM, "region=global").await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    let authorize = url::Url::parse(answer.location()).unwrap();
    let query: std::collections::HashMap<_, _> = authorize.query_pairs().into_owned().collect();
    let mut callback = url::Url::parse(&query["redirect_uri"]).unwrap();
    callback
        .query_pairs_mut()
        .append_pair("code", "code-1")
        .append_pair("state", &query["state"])
        .append_pair("iss", &meshy.url);
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(callback)
        .header(header::ACCEPT_LANGUAGE, accept_language)
        .send()
        .await
        .unwrap();
    let answered = Instant::now();
    assert_eq!(response.status(), 200);
    (response.text().await.unwrap(), answered)
}

/// A gateway whose management page and website each have an import service
/// on the fixture (Blender, the mock CDN), both redeeming with the gateway's
/// account at `meshy`.
struct Surfaces {
    gw: Gateway,
    fx: ContractFixture,
    website: ImportService,
}

impl Surfaces {
    /// The fixture comes first, so a stand-in for Meshy can hand out its
    /// model before the gateway knows where Meshy is.
    async fn fixture() -> (tempfile::TempDir, GatewayState, ContractFixture) {
        let registry = tempfile::tempdir().unwrap();
        let gs = gateway_state(registry.path());
        let fx = ContractFixture::start(&gs).await;
        (registry, gs, fx)
    }

    fn start(
        (registry, gs, fx): (tempfile::TempDir, GatewayState, ContractFixture),
        issuer: &str,
    ) -> Self {
        let service = |gs: &GatewayState, admin: &AdminState| {
            fx.import_service(gs)
                .with_ticket_redeemer(Arc::new(admin.account.clone()))
        };
        let gw = Gateway::build_on(registry, gs, Some(issuer), |gs, admin| {
            Some(service(gs, admin))
        });
        // The website's service, as an extension builds one for the gateway.
        let website = service(&gw.gs, &gw.admin);
        GatewayImports::for_gateway(&gw.gs).add(&website);
        Self { gw, fx, website }
    }

    async fn submit(&self, service: &ImportService, n: u32, name: &str) -> String {
        let accepted = service
            .submit(
                &json!({"dcc_type": "blender", "ticket": ticket(n), "name": name}),
                "/test",
            )
            .await
            .unwrap();
        accepted.job_id
    }

    fn job(&self, service: &ImportService, job_id: &str) -> Value {
        serde_json::to_value(service.job(job_id).unwrap()).unwrap()
    }

    async fn wait_for(
        &self,
        service: &ImportService,
        job_id: &str,
        done: impl Fn(&Value) -> bool,
    ) -> Value {
        let give_up = Instant::now() + Duration::from_secs(20);
        loop {
            let job = self.job(service, job_id);
            if done(&job) {
                return job;
            }
            assert!(Instant::now() < give_up, "{job_id}: {job}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn awaiting(&self, service: &ImportService, job_id: &str) {
        let job = self
            .wait_for(service, job_id, |job| job["stage"] == "awaiting_account")
            .await;
        assert_eq!(job["status"], "running", "{job}");
    }
}

/// The page lists the imports waiting for an account from every surface,
/// the website's and the management page's, oldest first, by name and
/// application; its cancel button cancels one, for the gateway's own page
/// only.
#[tokio::test]
async fn the_page_lists_and_cancels_waiting_imports_from_every_surface() {
    let surfaces = Surfaces::start(Surfaces::fixture().await, "http://127.0.0.1:9");
    let gw = &surfaces.gw;
    let admin = gw.admin.imports().clone();
    let from_website = surfaces.submit(&surfaces.website, 1, "Hero").await;
    surfaces.awaiting(&surfaces.website, &from_website).await;
    let from_admin = surfaces.submit(&admin, 2, "Robot").await;
    surfaces.awaiting(&admin, &from_admin).await;

    let page = get(&gw.router, "/connect?region=global", FROM_WEBSITE).await;
    assert_eq!(page.status, StatusCode::OK);
    let t = page::texts(PageLanguage::En);
    let hero = page
        .body
        .find("<strong>Hero</strong>")
        .expect("the website's import");
    let robot = page
        .body
        .find("<strong>Robot</strong>")
        .expect("the management page's import");
    assert!(hero < robot, "oldest first");
    assert!(page.body.contains("<span>Blender</span>"));
    let cancel = format!("/connect/imports/{from_website}/cancel");
    assert!(page.body.contains(&format!("action=\"{cancel}\"")));
    assert!(!page.body.contains(&ticket(1)), "the ticket is shown");

    // Not from another page.
    let mut foreign = OWN_FORM.to_vec();
    foreign[1] = ("origin", "https://evil.example");
    foreign[2] = ("sec-fetch-site", "cross-site");
    let answer = post_form(&gw.router, &cancel, &foreign, "region=global").await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(answer.error(), "origin_not_allowed");
    answer.assert_unframeable("cancel from another site");
    surfaces.awaiting(&surfaces.website, &from_website).await;
    // Nor with a link that is not valid.
    let answer = post_form(&gw.router, &cancel, OWN_FORM, "region=xx").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    answer.assert_unframeable("cancel with an invalid link");
    surfaces.awaiting(&surfaces.website, &from_website).await;

    // The page's own button: the job ends cancelled and the page shows again.
    let answer = post_form(&gw.router, &cancel, OWN_FORM, "region=cn").await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    assert_eq!(answer.location(), "/connect?region=cn");
    answer.assert_unframeable("cancel");
    let job = surfaces.job(&surfaces.website, &from_website);
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "cancelled", "{job}");
    let page = get(&gw.router, "/connect?region=cn", FROM_WEBSITE).await;
    assert!(!page.body.contains("<strong>Hero</strong>"));
    assert!(page.body.contains("<strong>Robot</strong>"));

    // An unknown or ended job: the page shows again and says that nothing
    // was cancelled; nothing else happens.
    for job_id in ["job-unknown", from_website.as_str()] {
        let answer = post_form(
            &gw.router,
            &format!("/connect/imports/{job_id}/cancel"),
            OWN_FORM,
            "region=global",
        )
        .await;
        assert_eq!(answer.status, StatusCode::CONFLICT, "{job_id}");
        assert!(answer.body.contains(t.not_cancelled), "{job_id}");
        assert!(answer.body.contains("<strong>Robot</strong>"), "{job_id}");
        answer.assert_unframeable(job_id);
    }
    let job = surfaces.job(&surfaces.website, &from_website);
    assert_eq!(job["code"], "cancelled", "{job}");
    surfaces.awaiting(&admin, &from_admin).await;
    assert!(surfaces.fx.adapter_calls().is_empty());
    gw.link_untouched("after cancelling");
}

/// The whole way through the page: an import waits for an account, the user
/// opens the page from the website and presses the button, Meshy's
/// authorization page sends the browser back to the callback, whose page
/// says the import goes on, and the import redeems its ticket within two
/// seconds and reaches Blender.
#[tokio::test]
async fn signing_in_from_the_page_lets_a_waiting_import_go_on_within_two_seconds() {
    let fixture = Surfaces::fixture().await;
    let meshy = Meshy::start(&fixture.2).await;
    let surfaces = Surfaces::start(fixture, &meshy.url);
    let gw = &surfaces.gw;
    let admin = gw.admin.imports().clone();
    let job_id = surfaces.submit(&admin, 1, "Hero").await;
    surfaces.awaiting(&admin, &job_id).await;
    assert_eq!(
        surfaces.job(&admin, &job_id)["account_issue"],
        "account_not_linked"
    );

    let page = get(&gw.router, "/connect?region=global", FROM_WEBSITE).await;
    assert!(page.body.contains("<strong>Hero</strong>"), "{}", page.body);
    assert!(meshy.redeems.lock().is_empty());

    // Meshy's authorization page sends the browser back.
    let (callback_page, signed_in) = sign_in_from_the_page(gw, &meshy, "zh-CN,zh;q=0.9").await;
    assert!(
        callback_page.contains("等待这个账号的导入会自动继续，可以关掉这个页面。"),
        "{callback_page}"
    );

    let job = surfaces
        .wait_for(&admin, &job_id, |job| job["status"] != "running")
        .await;
    assert_eq!(job["status"], "ok", "{job}");
    let redeems = meshy.redeems.lock().clone();
    assert_eq!(redeems.len(), 1);
    let reaction = redeems[0].saturating_duration_since(signed_in);
    assert!(
        reaction <= Duration::from_secs(2),
        "redeemed {reaction:?} after the sign-in"
    );
    assert_eq!(surfaces.fx.adapter_calls().len(), 1);
    assert_eq!(gw.admin.account.view().state, AccountState::SignedIn);
    let page = get(&gw.router, "/connect?region=global", FROM_WEBSITE).await;
    assert!(!page.body.contains("<strong>Hero</strong>"));
}

/// The page, a sign-in from it, the import going on, a refused cancel and a
/// sign-in that cannot start log no ticket, token, code, sign-in state or
/// user.
#[tokio::test]
async fn the_page_logs_no_ticket_token_code_state_or_user() {
    let fixture = Surfaces::fixture().await;
    let meshy = Meshy::start(&fixture.2).await;
    let surfaces = Surfaces::start(fixture, &meshy.url);
    let gw = &surfaces.gw;
    let admin = gw.admin.imports().clone();
    let (logs, guard) = crate::gateway::import::test_logs::Logs::capture();

    let job_id = surfaces.submit(&admin, 1, "Hero").await;
    surfaces.awaiting(&admin, &job_id).await;
    get(&gw.router, "/connect?region=global", FROM_WEBSITE).await;
    // The sign-in the page starts, which the browser below finishes.
    let answer = post_form(&gw.router, "/connect/sign-in", OWN_FORM, "region=global").await;
    let authorize = url::Url::parse(answer.location()).unwrap();
    let state = authorize
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    sign_in_from_the_page(gw, &meshy, "en").await;
    let job = surfaces
        .wait_for(&admin, &job_id, |job| job["status"] != "running")
        .await;
    assert_eq!(job["status"], "ok", "{job}");
    let cancel = format!("/connect/imports/{job_id}/cancel");
    let refused = post_form(&gw.router, &cancel, OWN_FORM, "region=global").await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    let broken = Gateway::build(Some("not an address"), |_, _| None);
    let failed = post_form(
        &broken.router,
        "/connect/sign-in",
        OWN_FORM,
        "region=global",
    )
    .await;
    assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
    drop(guard);

    let logged = logs.text();
    assert!(
        logged.contains("could not start the Meshy sign-in"),
        "{logged}"
    );
    for secret in [
        ticket(1),
        "access-1".to_string(),
        "refresh-1".to_string(),
        "code-1".to_string(),
        "user-1".to_string(),
        state,
    ] {
        assert!(!logged.contains(&secret), "{secret}: {logged}");
    }
}

/// A page left open may list an import that has gone on since, signed in
/// elsewhere: its cancel button then cancels nothing (Meshy may already be
/// preparing the model), and the page says so.
#[tokio::test]
async fn a_page_left_open_does_not_cancel_an_import_that_went_on() {
    let fixture = Surfaces::fixture().await;
    let meshy = Meshy::preparing(&fixture.2).await;
    let surfaces = Surfaces::start(fixture, &meshy.url);
    let gw = &surfaces.gw;
    let admin = gw.admin.imports().clone();
    let job_id = surfaces.submit(&admin, 1, "Hero").await;
    surfaces.awaiting(&admin, &job_id).await;
    let page = get(&gw.router, "/connect?region=global", FROM_WEBSITE).await;
    let cancel = format!("/connect/imports/{job_id}/cancel");
    assert!(
        page.body.contains(&format!("action=\"{cancel}\"")),
        "{}",
        page.body
    );

    // Another tab signs in; the import goes on and Meshy prepares the model.
    sign_in_from_the_page(gw, &meshy, "en").await;
    surfaces
        .wait_for(&admin, &job_id, |job| job["stage"] == "preparing")
        .await;

    // The first tab's button.
    let answer = post_form(&gw.router, &cancel, OWN_FORM, "region=global").await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.body);
    assert!(
        answer
            .body
            .contains(page::texts(PageLanguage::En).not_cancelled),
        "{}",
        answer.body
    );
    assert!(
        !answer.body.contains("<strong>Hero</strong>"),
        "{}",
        answer.body
    );
    answer.assert_unframeable("not cancelled");
    let job = surfaces.job(&admin, &job_id);
    assert_eq!(job["status"], "running", "{job}");
    assert_eq!(job["stage"], "preparing", "{job}");
    assert!(!meshy.redeems.lock().is_empty());
}

/// A website import (non-interactive) waiting for each account issue is
/// listed by name and application only: the page shows neither its ticket
/// nor anything of the signed-in account.
#[tokio::test]
async fn the_page_shows_no_ticket_or_account_details_of_a_website_import() {
    use crate::gateway::import::testing::{MockAnswer, MockRedeemer};
    use meshy_dcc_cloud::SignIn;
    use meshy_dcc_cloud::redeem::RedeemFailure;

    let (registry, gs, fx) = Surfaces::fixture().await;
    let gw = Gateway::build_on(registry, gs, Some("http://127.0.0.1:9"), |_, _| None);
    gw.sign_in("global");
    for (issue, sign_in, failure) in [
        ("account_not_linked", SignIn::SignedOut, None),
        (
            "account_reauth_required",
            SignIn::ReauthRequired,
            Some(RedeemFailure::ReauthRequired),
        ),
        (
            "account_mismatch",
            SignIn::SignedIn {
                id: "sign-in-58d1aa".into(),
            },
            Some(RedeemFailure::AccountMismatch),
        ),
    ] {
        let redeemer = MockRedeemer::signed_in();
        redeemer.set_sign_in(sign_in);
        if let Some(failure) = failure {
            redeemer.answer(&ticket(7), MockAnswer::Fail(failure));
        }
        let website = fx
            .import_service(&gw.gs)
            .with_ticket_redeemer(redeemer)
            .non_interactive();
        GatewayImports::for_gateway(&gw.gs).add(&website);
        let accepted = website
            .submit(
                &json!({"dcc_type": "blender", "ticket": ticket(7), "name": "Hero"}),
                "/webapp/v1",
            )
            .await
            .unwrap();
        let give_up = Instant::now() + Duration::from_secs(20);
        let job = loop {
            let job = serde_json::to_value(website.job(&accepted.job_id).unwrap()).unwrap();
            if job["stage"] == "awaiting_account" || Instant::now() > give_up {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(job["account_issue"], issue, "{job}");

        let page = get(&gw.router, "/connect?region=global", FROM_WEBSITE).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains("<strong>Hero</strong>"), "{issue}");
        for secret in [
            ticket(7).as_str(),
            "mdt_",
            "user-7f3a9c2e",
            "sign-in-58d1aa",
            "access-61b0d7",
            "refresh-93c4e2",
            "issuer.example.test",
            "hero.glb",
        ] {
            assert!(!page.body.contains(secret), "{issue}: {secret}");
        }
        website.cancel(&accepted.job_id).unwrap();
    }
}
