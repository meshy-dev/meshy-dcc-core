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
//! - Another site may reach the page only by a top-level navigation
//!   (`Sec-Fetch-Mode: navigate`, `Sec-Fetch-Dest: document`), never by a
//!   script or a frame, and no page may frame it.
//! - Its buttons answer only the gateway's own pages ([`own_page_only`]).
//!
//! The page answers every request itself, refusals included, so that no
//! answer can be framed; its checks are stricter than the gateway's origin
//! guard, and it is mounted outside that guard. The buttons are behind it.

mod page;
#[cfg(test)]
mod tests;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, RawQuery, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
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

/// The page, to mount outside the gateway's origin guard: it checks every
/// request itself and answers each one unframeable.
pub fn page_router(state: ConnectState) -> Router {
    checked(
        Router::new()
            .route(CONNECT_PAGE_PATH, get(handle_page))
            .route_layer(from_fn(page_guard)),
        state,
    )
}

/// The page's buttons, to mount behind the gateway's origin guard.
pub fn buttons_router(state: ConnectState) -> Router {
    checked(
        Router::new()
            .route(SIGN_IN_PATH, post(handle_sign_in))
            .route(CANCEL_ROUTE, post(handle_cancel))
            .route_layer(from_fn(own_page_only))
            .route_layer(DefaultBodyLimit::max(FORM_LIMIT)),
        state,
    )
}

/// `router` for this computer only, never framed or cached.
fn checked(router: Router<ConnectState>, state: ConnectState) -> Router {
    router
        .route_layer(from_fn(host_guard))
        .route_layer(from_fn(local_only))
        .route_layer(from_fn(page_headers))
        .with_state(state)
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
    let account = state.account.view();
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
    let authorize_url = match state.account.start_link(region).await {
        Ok(start) => state.account.authorize_url(region, &start.params),
        Err(err) => Err(err),
    };
    match authorize_url {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(err) => {
            tracing::debug!("could not start the Meshy sign-in: {err}");
            // Nobody can finish a sign-in without its authorization page.
            state.account.cancel_link();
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

/// The region a query or form names: one `region` field, spelled exactly
/// `global` or `cn`. Other fields are ignored.
fn named_region(encoded: &[u8]) -> Option<Region> {
    let mut regions = url::form_urlencoded::parse(encoded)
        .filter(|(key, _)| key == "region")
        .map(|(_, value)| value);
    let region = regions.next()?;
    if regions.next().is_some() {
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
/// port, so a page that reached the gateway through DNS rebinding cannot
/// load the page or press its buttons.
async fn host_guard(req: Request<Body>, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    if !host.is_some_and(is_exact_loopback_authority) {
        return forbidden(
            "host_not_allowed",
            "open this page at http://127.0.0.1 on the computer Meshy DCC runs on",
        );
    }
    next.run(req).await
}

/// Route layer of the page: a browser may load it from this site, by typing
/// its address, or from another site by a top-level navigation only. A
/// script's request (it carries `Origin` or another `Sec-Fetch-Mode`) or a
/// frame's is refused. Programs that are not browsers send neither header.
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
    let fetch = |name: &str| {
        headers
            .get(name)
            .map(|value| value.to_str().unwrap_or_default())
    };
    // A navigation carries no `Origin`: a request that does is a script's.
    if headers.contains_key(header::ORIGIN) && !from_own_page(headers) {
        return false;
    }
    match fetch("sec-fetch-site") {
        None | Some("same-origin" | "none") => true,
        Some(_) => {
            fetch("sec-fetch-mode") == Some("navigate")
                && fetch("sec-fetch-dest") == Some("document")
        }
    }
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
