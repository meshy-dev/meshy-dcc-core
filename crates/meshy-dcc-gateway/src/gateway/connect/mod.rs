//! The connect page, `GET /connect?region=<global|cn>`: where the user
//! connects Meshy DCC on this computer to a Meshy account while an import
//! waits for one. Meshy's website opens it in a new tab.
//!
//! - The page shows the account state and the imports waiting for an
//!   account, in fixed wording ([`page`]). Opening it changes nothing: its
//!   buttons start a sign-in at `region` (in the gateway's shared sign-in
//!   table, then on to Meshy's authorization page) and cancel a waiting
//!   import.
//! - `region` is exactly `global` or `cn`. Anything else, or none, shows
//!   that the link is not valid, without a button.
//! - It is served to loopback peers only, named `127.0.0.1`, `localhost` or
//!   `[::1]` in `Host`; `MESHY_DCC_GATEWAY_ALLOWED_HOSTS` does not apply.
//! - A browser reaches the page only by a top-level navigation
//!   (`Sec-Fetch-Mode: navigate`, `Sec-Fetch-Dest: document`), from any
//!   site, never by a script or a frame, and no page may frame it.
//! - Its buttons answer only the page's own forms ([`own_page_only`],
//!   `Sec-Fetch-Site: same-origin`).
//!
//! The page and its buttons answer every request themselves, refusals,
//! preflights and wrong methods included, so that no answer can be framed
//! and none carries CORS headers: no script needs to read them. Their checks
//! are stricter than the gateway's origin guard, and they are mounted
//! outside that guard and the gateway's CORS.

mod page;
#[cfg(test)]
mod tests;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, RawQuery, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{MethodRouter, any, get, post};
use serde_json::json;

use meshy_dcc_cloud::{PageLanguage, Region};

use super::account::GatewayAccount;
use super::admin::application::cloud::{from_own_page, own_page_only};
use super::admin::application::product::local_only;
use super::admin::state::AdminState;
use super::import::GatewayImports;
use super::origin_guard::is_exact_loopback_authority;

/// Where the page is served.
const CONNECT_PAGE_PATH: &str = "/connect";

/// The button that starts a sign-in.
pub(crate) const SIGN_IN_PATH: &str = "/connect/sign-in";

/// The button that cancels a waiting import.
const CANCEL_ROUTE: &str = "/connect/imports/{job_id}/cancel";

/// The largest form a button sends.
const FORM_LIMIT: usize = 1024;

/// What the page shows and its buttons change.
#[derive(Clone)]
pub struct ConnectState {
    account: GatewayAccount,
    imports: GatewayImports,
}

impl ConnectState {
    /// The account and the imports of the gateway the management page
    /// serves.
    #[must_use]
    pub fn for_admin(admin: &AdminState) -> Self {
        Self {
            account: admin.account.clone(),
            imports: GatewayImports::for_gateway(&admin.gateway),
        }
    }
}

/// The page and its buttons, to mount outside the gateway's origin guard and
/// CORS: they check every request themselves and answer each one
/// unframeable, without CORS headers.
pub fn router(state: ConnectState) -> Router {
    Router::new()
        .route(
            CONNECT_PAGE_PATH,
            checked(get(handle_page).route_layer(from_fn(page_guard))),
        )
        .route(SIGN_IN_PATH, checked(button(post(handle_sign_in))))
        .route(CANCEL_ROUTE, checked(button(post(handle_cancel))))
        // Nothing else is under the page's path; these answer as the page
        // does, not as the gateway's other paths.
        .route("/connect/", checked(any(not_found)))
        .route("/connect/{*rest}", checked(any(not_found)))
        .with_state(state)
}

/// Whether `path` is the page's path or under it, where the page answers
/// every request itself.
pub fn is_under_page_path(path: &str) -> bool {
    path.strip_prefix(CONNECT_PAGE_PATH)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

async fn not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

/// A button: the page's own forms only, a small form.
fn button(route: MethodRouter<ConnectState>) -> MethodRouter<ConnectState> {
    route
        .route_layer(from_fn(button_guard))
        .route_layer(DefaultBodyLimit::max(FORM_LIMIT))
}

/// `route` for this computer only, never framed or cached. These layers
/// wrap every answer of the route, a wrong method's included. (On the
/// router they would also wrap its fallback, which would then replace the
/// gateway's own when merged into it.)
fn checked(route: MethodRouter<ConnectState>) -> MethodRouter<ConnectState> {
    route
        .layer(from_fn(host_guard))
        .layer(from_fn(local_only))
        .layer(from_fn(page_headers))
}

/// The page for `region`.
fn page_url(region: Region) -> String {
    format!("{CONNECT_PAGE_PATH}?region={}", region.as_str())
}

/// Where the button that cancels job `job_id` posts.
fn cancel_path(job_id: &str) -> String {
    CANCEL_ROUTE.replace("{job_id}", job_id)
}

/// `GET /connect?region=<global|cn>`. Reads the credential file and the
/// jobs; starts nothing.
async fn handle_page(
    State(state): State<ConnectState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let language = language(&headers);
    let Some(region) = named_region(query.unwrap_or_default().as_bytes()) else {
        return html(
            StatusCode::BAD_REQUEST,
            language,
            page::invalid_link(language),
        );
    };
    connect_page(&state, StatusCode::OK, language, region, false)
}

/// The page as it is now. Reads the credential file and the jobs.
fn connect_page(
    state: &ConnectState,
    status: StatusCode,
    language: PageLanguage,
    region: Region,
    not_cancelled: bool,
) -> Response {
    // The website sends the user here to sign in again when it is told so.
    let account = state.account.usable_view();
    let waiting = state.imports.awaiting_account();
    html(
        status,
        language,
        page::connect(language, region, &account, &waiting, not_cancelled),
    )
}

/// `POST /connect/sign-in` with `region`: start (or hand out the waiting)
/// sign-in at `region` and go on to Meshy's authorization page.
async fn handle_sign_in(
    State(state): State<ConnectState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let language = language(&headers);
    let Some(region) = named_region(&body) else {
        return html(
            StatusCode::BAD_REQUEST,
            language,
            page::invalid_link(language),
        );
    };
    let started = state.account.start_link(region).await.and_then(|start| {
        state
            .account
            .authorize_url(region, &start.params)
            .inspect_err(|_| {
                // Nobody can finish a sign-in this button started without
                // its authorization page: close it. A sign-in another surface
                // started, which the button only reused or which has
                // replaced this one since, stays.
                state.account.cancel_started_link(&start);
            })
    });
    match started {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(err) => {
            tracing::debug!("could not start the Meshy sign-in: {err}");
            html(
                StatusCode::INTERNAL_SERVER_ERROR,
                language,
                page::sign_in_failed(language, region),
            )
        }
    }
}

/// `POST /connect/imports/{job_id}/cancel` with `region`: cancel the import
/// while it waits for an account and show the page again. A page left open
/// may list an import that has gone on since: that one is not cancelled,
/// and the page says so.
async fn handle_cancel(
    State(state): State<ConnectState>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    body: Bytes,
) -> Response {
    let language = language(&headers);
    let Some(region) = named_region(&body) else {
        return html(
            StatusCode::BAD_REQUEST,
            language,
            page::invalid_link(language),
        );
    };
    if state.imports.cancel_awaiting_account(&job_id) {
        return Redirect::to(&page_url(region)).into_response();
    }
    tracing::debug!(
        job_id,
        "the import is not waiting for an account; not cancelled"
    );
    connect_page(&state, StatusCode::CONFLICT, language, region, true)
}

/// The language the browser prefers.
fn language(headers: &HeaderMap) -> PageLanguage {
    PageLanguage::from_accept_language(
        headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|value| value.to_str().ok()),
    )
}

/// The region a query or form names: one `region` field (and none named so
/// in another case), spelled exactly `global` or `cn`. Other fields are
/// ignored.
fn named_region(encoded: &[u8]) -> Option<Region> {
    let mut regions =
        url::form_urlencoded::parse(encoded).filter(|(key, _)| key.eq_ignore_ascii_case("region"));
    let (key, region) = regions.next()?;
    if key != "region" || regions.next().is_some() {
        return None;
    }
    Region::parse_exact(&region)
}

/// A page in `language`.
fn html(status: StatusCode, language: PageLanguage, body: String) -> Response {
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_LANGUAGE,
        HeaderValue::from_static(language.tag()),
    );
    headers.append(header::VARY, HeaderValue::from_static("Accept-Language"));
    response
}

fn forbidden(code: &str, message: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(json!({"ok": false, "error": code, "message": message})),
    )
        .into_response()
}

/// Route layer: `Host` must be `127.0.0.1`, `localhost` or `[::1]` with a
/// port, sent once, so a page that reached the gateway through DNS rebinding
/// cannot load the page or press its buttons.
async fn host_guard(req: Request<Body>, next: Next) -> Response {
    let host = single(req.headers(), header::HOST.as_str());
    if !host.is_ok_and(|host| host.is_some_and(is_exact_loopback_authority)) {
        return forbidden(
            "host_not_allowed",
            "open this page at http://127.0.0.1 on the computer Meshy DCC runs on",
        );
    }
    next.run(req).await
}

/// Route layer of the page: a browser may load it only by a top-level
/// navigation, from this site, another site, or its address typed in. A
/// script's request (it carries `Origin`, or another `Sec-Fetch-Mode`) or a
/// frame's is refused, as is Fetch Metadata that is partial, repeated or
/// unknown. Programs that are not browsers send none of these headers.
async fn page_guard(req: Request<Body>, next: Next) -> Response {
    if !page_request_allowed(req.headers()) {
        return forbidden(
            "origin_not_allowed",
            "another site can open this page only as a page of its own, not load or frame it",
        );
    }
    next.run(req).await
}

fn page_request_allowed(headers: &HeaderMap) -> bool {
    // A navigation carries no `Origin`: a request that does is a script's.
    if headers.contains_key(header::ORIGIN) && !from_own_page(headers) {
        return false;
    }
    matches!(fetched(headers), Fetched::Unmarked | Fetched::Navigation(_))
}

/// Route layer of the buttons: only the page's own forms may press them, or
/// a program, as the management page's own routes allow.
async fn button_guard(req: Request<Body>, next: Next) -> Response {
    if !matches!(
        fetched(req.headers()),
        Fetched::Unmarked | Fetched::Navigation("same-origin")
    ) {
        return forbidden(
            "origin_not_allowed",
            "only this page, opened on the computer Meshy DCC runs on, can press this button",
        );
    }
    own_page_only(req, next).await
}

/// How a request was made, by its Fetch Metadata (`Sec-Fetch-Site`,
/// `Sec-Fetch-Mode`, `Sec-Fetch-Dest`).
enum Fetched<'a> {
    /// None of them: a program, or a browser too old to send them. Opening
    /// the page changes nothing, and no other page can frame it or read it.
    Unmarked,
    /// A browser's top-level navigation from `Sec-Fetch-Site`: a link or a
    /// form on a page, or an address typed in (`none`).
    Navigation(&'a str),
    /// Anything else: a script's request, a frame's, or metadata that is
    /// partial, repeated or unknown.
    Other,
}

fn fetched(headers: &HeaderMap) -> Fetched<'_> {
    let (Ok(site), Ok(mode), Ok(dest)) = (
        single(headers, "sec-fetch-site"),
        single(headers, "sec-fetch-mode"),
        single(headers, "sec-fetch-dest"),
    ) else {
        return Fetched::Other;
    };
    match (site, mode, dest) {
        (None, None, None) => Fetched::Unmarked,
        (
            Some(site @ ("same-origin" | "same-site" | "cross-site" | "none")),
            Some("navigate"),
            Some("document"),
        ) => Fetched::Navigation(site),
        _ => Fetched::Other,
    }
}

/// Header `name`, if sent: once, as text. Sent more than once, or not as
/// text, it is refused.
fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    value.to_str().map(Some).map_err(|_| ())
}

/// Route layer: no page may frame the page or its answers, and they are
/// never cached. The referrer stays on this site, which keeps `Origin` on
/// the page's own forms.
async fn page_headers(req: Request<Body>, next: Next) -> Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'",
        ),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "same-origin"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}
