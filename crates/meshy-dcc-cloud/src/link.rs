//! Browser sign-in sessions: the loopback `/callback` side of OAuth 2.1
//! Authorization Code + PKCE (`S256`).
//!
//! [`AuthManager::start_link`] needs no network: it makes the PKCE pair and
//! `state`, listens on `127.0.0.1:0` and returns at once. The code exchange
//! happens when the browser comes back, after which the callback page shows
//! the outcome in fixed wording, in the browser's language when it is one of
//! the management page's four ([`PageLanguage`]). `meshy-dcc auth login`, the
//! admin page, the connect page and the website's account connection all use
//! it.
//!
//! A callback is checked in this order: `state` (constant time), RFC 9207
//! `iss`, then `error` or `code`. A request whose `state` does not match gets
//! a 400 and the session keeps waiting. On success the credentials are written
//! before the session reports [`LinkOutcome::SignedIn`].

use std::fmt;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};

use crate::CloudError;
use crate::PageLanguage;
use crate::oauth::{
    AuthManager, CallbackParams, DEFAULT_HTTP_TIMEOUT, OAuthMetadata, PkceChallenge,
    generate_state, state_matches, validate_callback_query,
};
use crate::page_frame::{Frame, Symbol};
use crate::token_store::StoredCredentials;

/// How long a sign-in waits for the browser.
pub const LINK_TTL: Duration = Duration::from_secs(600);

/// How long the code exchange may take once the browser is back.
pub const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long storing the tokens may wait for a refresh in flight: past that
/// refresh's own HTTP timeout, with room to write.
const SAVE_TIMEOUT: Duration = Duration::from_secs(DEFAULT_HTTP_TIMEOUT.as_secs() + 15);

/// How long the listener may take to close once the session ended.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// The longest a session runs past its TTL: a callback that took the
/// verifier just before it ran out finishes its exchange and save, then the
/// listener closes. `on_finish` has run by then.
pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(
    EXCHANGE_TIMEOUT.as_secs() + SAVE_TIMEOUT.as_secs() + 2 * CLOSE_GRACE.as_secs(),
);

/// What the browser needs to start the sign-in.
///
/// The custom [`fmt::Debug`] implementation redacts `state`.
#[derive(Clone, PartialEq, Eq)]
pub struct LinkParams {
    /// 32 random bytes, unpadded base64url (43 characters).
    pub state: String,
    /// PKCE `S256` challenge (43 characters); the verifier never leaves.
    pub code_challenge: String,
    /// `http://127.0.0.1:<port>/callback`.
    pub redirect_uri: String,
}

impl fmt::Debug for LinkParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkParams")
            .field("state", &"[REDACTED]")
            .field("code_challenge", &self.code_challenge)
            .field("redirect_uri", &self.redirect_uri)
            .finish()
    }
}

/// How a sign-in session ended. Reported exactly once.
pub enum LinkOutcome {
    /// The credentials are stored.
    SignedIn(Box<StoredCredentials>),
    /// The user declined on the authorization page.
    AccessDenied,
    /// The browser came back but no credentials came of it.
    ExchangeFailed(CloudError),
    /// No valid callback in time.
    Expired,
    /// The session was dropped or replaced before it finished.
    Cancelled,
}

impl LinkOutcome {
    /// The `link_error` this outcome records, if it is a failure the user
    /// should hear about.
    #[must_use]
    pub fn link_error(&self) -> Option<&'static str> {
        match self {
            Self::AccessDenied => Some("access_denied"),
            Self::ExchangeFailed(_) => Some("exchange_failed"),
            Self::Expired => Some("expired"),
            Self::SignedIn(_) | Self::Cancelled => None,
        }
    }
}

impl fmt::Debug for LinkOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SignedIn(_) => "SignedIn",
            Self::AccessDenied => "AccessDenied",
            Self::ExchangeFailed(_) => "ExchangeFailed",
            Self::Expired => "Expired",
            Self::Cancelled => "Cancelled",
        })
    }
}

/// A sign-in waiting for the browser. Dropping it ends the session
/// ([`LinkOutcome::Cancelled`] unless it already ended) and closes the
/// listener. A callback still exchanging its code then stores nothing, also
/// one that arrived just before the session expired.
pub struct LinkSession {
    params: LinkParams,
    expires_at: Instant,
    /// Set at once on drop, whatever the listener is waiting for.
    cancelled: Arc<AtomicBool>,
    cancel: Option<oneshot::Sender<()>>,
}

impl LinkSession {
    #[must_use]
    pub fn params(&self) -> &LinkParams {
        &self.params
    }

    /// When the listener stops waiting.
    #[must_use]
    pub fn expires_at(&self) -> Instant {
        self.expires_at
    }

    /// How much longer the listener waits.
    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.expires_at.saturating_duration_since(Instant::now())
    }
}

impl fmt::Debug for LinkSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkSession")
            .field("params", &self.params)
            .field("remaining", &self.remaining())
            .finish()
    }
}

impl Drop for LinkSession {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }
}

type FinishFn = Box<dyn FnOnce(LinkOutcome) + Send>;

struct Shared {
    manager: AuthManager,
    metadata: OAuthMetadata,
    params: LinkParams,
    /// Taken by the one callback that gets to exchange its code.
    verifier: Mutex<Option<String>>,
    finish: Mutex<Option<FinishFn>>,
    /// Shared with the [`LinkSession`], which sets it when dropped.
    cancelled: Arc<AtomicBool>,
    done: watch::Sender<bool>,
}

impl Shared {
    fn finish(&self, outcome: LinkOutcome) {
        let finish = self.finish.lock().take();
        if let Some(finish) = finish {
            finish(outcome);
        }
        self.done.send_replace(true);
    }
}

impl AuthManager {
    /// Start a browser sign-in that waits `ttl` for the callback, exchanging
    /// the code at `metadata.token_endpoint`. Needs no network. `on_finish`
    /// runs once when the session ends; on success the credentials are
    /// already stored by then.
    pub async fn start_link<F>(
        &self,
        metadata: OAuthMetadata,
        ttl: Duration,
        on_finish: F,
    ) -> Result<LinkSession, CloudError>
    where
        F: FnOnce(LinkOutcome) + Send + 'static,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let pkce = PkceChallenge::generate();
        let params = LinkParams {
            state: generate_state(),
            code_challenge: pkce.challenge.clone(),
            redirect_uri: format!("http://127.0.0.1:{port}/callback"),
        };
        let (done, _) = watch::channel(false);
        let cancelled = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            manager: self.clone(),
            metadata,
            params: params.clone(),
            verifier: Mutex::new(Some(pkce.verifier)),
            finish: Mutex::new(Some(Box::new(on_finish))),
            cancelled: cancelled.clone(),
            done,
        });
        let (cancel, cancel_received) = oneshot::channel();
        tokio::spawn(serve(listener, shared, cancel_received, ttl));
        Ok(LinkSession {
            params,
            expires_at: Instant::now() + ttl,
            cancelled,
            cancel: Some(cancel),
        })
    }
}

async fn serve(
    listener: TcpListener,
    shared: Arc<Shared>,
    cancelled: oneshot::Receiver<()>,
    ttl: Duration,
) {
    let app = Router::new()
        .route("/callback", get(callback))
        .with_state(shared.clone());
    let (stop, stopped) = oneshot::channel::<()>();
    let mut server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stopped.await;
            })
            .await;
    });

    let mut done = shared.done.subscribe();
    let ended_by_callback = tokio::select! {
        _ = cancelled => {
            shared.cancelled.store(true, Ordering::SeqCst);
            false
        }
        () = tokio::time::sleep(ttl) => false,
        _ = done.wait_for(|done| *done) => true,
    };
    if !ended_by_callback {
        // Close the door: a callback arriving from now on finds no verifier,
        // so nothing is exchanged or stored after the session ended.
        let exchanging = shared.verifier.lock().take().is_none();
        if exchanging && !shared.cancelled.load(Ordering::SeqCst) {
            // A callback took the verifier just before the TTL ran out: let
            // its exchange and save finish (both are bounded) unless the
            // session is dropped meanwhile, which sets `cancelled` directly.
            let wait = EXCHANGE_TIMEOUT + SAVE_TIMEOUT + CLOSE_GRACE;
            let _ = tokio::time::timeout(wait, done.wait_for(|done| *done)).await;
        }
    }

    let _ = stop.send(());
    if tokio::time::timeout(CLOSE_GRACE, &mut server)
        .await
        .is_err()
    {
        server.abort();
    }
    let outcome = if shared.cancelled.load(Ordering::SeqCst) {
        LinkOutcome::Cancelled
    } else {
        LinkOutcome::Expired
    };
    // A no-op when a callback already reported the outcome.
    shared.finish(outcome);
}

async fn callback(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let language = PageLanguage::from_accept_language(
        headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|value| value.to_str().ok()),
    );
    // Duplicated parameters or the wrong `state`: not this sign-in's
    // callback. The session keeps waiting for the real one.
    let Some(params) = CallbackParams::from_query(query.as_deref().unwrap_or_default()) else {
        return Page::NotThisSignIn.render(language);
    };
    if !state_matches(params.state.as_deref(), &shared.params.state) {
        return Page::NotThisSignIn.render(language);
    }
    let verifier = shared.verifier.lock().take();
    let Some(verifier) = verifier else {
        return Page::AlreadyFinished.render(language);
    };
    // The browser may close the connection at any moment, which drops this
    // handler: the exchange runs on its own task so the session always ends.
    let guard = FinishGuard(shared.clone());
    let page = tokio::spawn(async move {
        let page = exchange_and_save(&guard.0, params, verifier).await;
        drop(guard);
        page
    })
    .await
    .unwrap_or(Page::NotSaved);
    page.render(language)
}

/// Ends the session if the exchange task stops without reporting an outcome
/// (a panic): a no-op once it reported one.
struct FinishGuard(Arc<Shared>);

impl Drop for FinishGuard {
    fn drop(&mut self) {
        self.0.finish(LinkOutcome::ExchangeFailed(
            CloudError::AuthorizationTimeout,
        ));
    }
}

/// Exchange the callback's code with `verifier` and store the tokens,
/// reporting the outcome. Bounded by `EXCHANGE_TIMEOUT` + `SAVE_TIMEOUT`.
async fn exchange_and_save(shared: &Shared, params: CallbackParams, verifier: String) -> Page {
    if shared.cancelled.load(Ordering::SeqCst) {
        shared.finish(LinkOutcome::Cancelled);
        return Page::NoLongerWaiting;
    }

    let metadata = &shared.metadata;
    let code = match validate_callback_query(
        &params,
        &shared.params.state,
        &metadata.issuer,
        metadata.require_iss,
    ) {
        Ok(code) => code,
        Err(CloudError::AccessDenied) => {
            shared.finish(LinkOutcome::AccessDenied);
            return Page::Denied;
        }
        Err(err) => {
            shared.finish(LinkOutcome::ExchangeFailed(err));
            return Page::Refused;
        }
    };

    let manager = &shared.manager;
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", manager.client_id()),
        ("code", code.as_str()),
        ("redirect_uri", shared.params.redirect_uri.as_str()),
        ("code_verifier", verifier.as_str()),
        ("resource", metadata.resource.as_str()),
    ];
    let exchange = manager.exchange_form(&metadata.token_endpoint, &form);
    let tokens = match tokio::time::timeout(EXCHANGE_TIMEOUT, exchange).await {
        Ok(Ok(tokens)) => tokens,
        Ok(Err(err)) => {
            let page = Page::for_exchange_error(&err);
            shared.finish(LinkOutcome::ExchangeFailed(err));
            return page;
        }
        Err(_) => {
            shared.finish(LinkOutcome::ExchangeFailed(
                CloudError::AuthorizationTimeout,
            ));
            return Page::TimedOut;
        }
    };
    // Replaced by a newer sign-in while exchanging or waiting for the lock:
    // that one wins, and this one writes nothing. A timeout can only stop
    // the save while it waits for the lock, before anything is written.
    let save = manager.save_sign_in_unless(metadata.clone(), tokens, || {
        shared.cancelled.load(Ordering::SeqCst)
    });
    match tokio::time::timeout(SAVE_TIMEOUT, save).await {
        Ok(Ok(Some(creds))) => {
            shared.finish(LinkOutcome::SignedIn(Box::new(creds)));
            Page::Connected
        }
        Ok(Ok(None)) => {
            shared.finish(LinkOutcome::Cancelled);
            Page::NoLongerWaiting
        }
        Ok(Err(err)) => {
            shared.finish(LinkOutcome::ExchangeFailed(err));
            Page::NotSaved
        }
        Err(_) => {
            shared.finish(LinkOutcome::ExchangeFailed(
                CloudError::AuthorizationTimeout,
            ));
            Page::NotSaved
        }
    }
}

/// The callback pages. Every word is fixed here: nothing from the request,
/// the authorization server or the HTTP client is ever shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Connected,
    Denied,
    Network,
    Refused,
    TimedOut,
    NotSaved,
    NotThisSignIn,
    AlreadyFinished,
    NoLongerWaiting,
}

impl Page {
    fn for_exchange_error(err: &CloudError) -> Self {
        match err {
            CloudError::Http(_) => Self::Network,
            // A redirect is a proxy or captive portal in the way.
            CloudError::HttpStatus { status, .. } if (300..400).contains(status) => Self::Network,
            _ => Self::Refused,
        }
    }

    fn status(self) -> StatusCode {
        match self {
            Self::NotThisSignIn | Self::AlreadyFinished => StatusCode::BAD_REQUEST,
            Self::NoLongerWaiting => StatusCode::GONE,
            _ => StatusCode::OK,
        }
    }

    /// The heading and the sentence of the page in `language`.
    fn text(self, language: PageLanguage) -> (&'static str, &'static str) {
        use PageLanguage::{En, Ja, Ko, ZhCn};
        match (self, language) {
            (Self::Connected, En) => (
                "Meshy account connected",
                "Imports waiting for this account continue on their own. You can close this tab.",
            ),
            (Self::Connected, ZhCn) => (
                "已连接 Meshy 账号",
                "等待这个账号的导入会自动继续，可以关掉这个页面。",
            ),
            (Self::Connected, Ja) => (
                "Meshy アカウントを接続しました",
                "このアカウントを待っているインポートは自動的に続行されます。このタブは閉じてかまいません。",
            ),
            (Self::Connected, Ko) => (
                "Meshy 계정을 연결했습니다",
                "이 계정을 기다리던 가져오기는 자동으로 계속됩니다. 이 탭은 닫아도 됩니다.",
            ),
            (Self::Denied, En) => (
                "Connection cancelled",
                "Nothing changed on this computer. You can close this tab.",
            ),
            (Self::Denied, ZhCn) => ("已取消连接", "本机没有任何改动，可以关掉这个页面。"),
            (Self::Denied, Ja) => (
                "接続をキャンセルしました",
                "このコンピューターでは何も変更されていません。このタブは閉じてかまいません。",
            ),
            (Self::Denied, Ko) => (
                "연결을 취소했습니다",
                "이 컴퓨터에서는 아무것도 바뀌지 않았습니다. 이 탭은 닫아도 됩니다.",
            ),
            (Self::Network, En) => (
                "Could not reach Meshy",
                "Meshy DCC could not finish signing in. Check your network or proxy settings, then connect again.",
            ),
            (Self::Network, ZhCn) => (
                "无法连上 Meshy",
                "Meshy DCC 没能完成登录。请检查网络或代理设置，然后重新连接。",
            ),
            (Self::Network, Ja) => (
                "Meshy に接続できませんでした",
                "Meshy DCC はサインインを完了できませんでした。ネットワークまたはプロキシの設定を確認してから、もう一度接続してください。",
            ),
            (Self::Network, Ko) => (
                "Meshy에 연결할 수 없습니다",
                "Meshy DCC가 로그인을 완료하지 못했습니다. 네트워크 또는 프록시 설정을 확인한 다음 다시 연결하세요.",
            ),
            (Self::Refused, En) => (
                "Meshy did not accept this sign-in",
                "Close this tab and connect again.",
            ),
            (Self::Refused, ZhCn) => ("Meshy 没有接受这次登录", "请关掉这个页面，重新连接。"),
            (Self::Refused, Ja) => (
                "Meshy はこのサインインを受け付けませんでした",
                "このタブを閉じて、もう一度接続してください。",
            ),
            (Self::Refused, Ko) => (
                "Meshy가 이 로그인을 받아들이지 않았습니다",
                "이 탭을 닫고 다시 연결하세요.",
            ),
            (Self::TimedOut, En) => (
                "Meshy took too long to answer",
                "Close this tab and connect again.",
            ),
            (Self::TimedOut, ZhCn) => ("Meshy 响应超时", "请关掉这个页面，重新连接。"),
            (Self::TimedOut, Ja) => (
                "Meshy からの応答がタイムアウトしました",
                "このタブを閉じて、もう一度接続してください。",
            ),
            (Self::TimedOut, Ko) => (
                "Meshy 응답 시간이 초과되었습니다",
                "이 탭을 닫고 다시 연결하세요.",
            ),
            (Self::NotSaved, En) => (
                "Could not save the sign-in",
                "Meshy DCC could not save the sign-in on this computer. Close this tab and connect again.",
            ),
            (Self::NotSaved, ZhCn) => (
                "无法保存登录",
                "Meshy DCC 没能在本机保存登录。请关掉这个页面，重新连接。",
            ),
            (Self::NotSaved, Ja) => (
                "サインインを保存できませんでした",
                "Meshy DCC はこのコンピューターにサインインを保存できませんでした。このタブを閉じて、もう一度接続してください。",
            ),
            (Self::NotSaved, Ko) => (
                "로그인을 저장할 수 없습니다",
                "Meshy DCC가 이 컴퓨터에 로그인을 저장하지 못했습니다. 이 탭을 닫고 다시 연결하세요.",
            ),
            (Self::NotThisSignIn, En) => (
                "Not the sign-in Meshy DCC is waiting for",
                "Start connecting again from Meshy.",
            ),
            (Self::NotThisSignIn, ZhCn) => {
                ("不是 Meshy DCC 正在等待的登录", "请从 Meshy 重新开始连接。")
            }
            (Self::NotThisSignIn, Ja) => (
                "Meshy DCC が待っているサインインではありません",
                "Meshy からもう一度接続を始めてください。",
            ),
            (Self::NotThisSignIn, Ko) => (
                "Meshy DCC가 기다리는 로그인이 아닙니다",
                "Meshy에서 다시 연결을 시작하세요.",
            ),
            (Self::AlreadyFinished, En) => (
                "This sign-in has already finished",
                "You can close this tab.",
            ),
            (Self::AlreadyFinished, ZhCn) => ("这次登录已经完成", "可以关掉这个页面。"),
            (Self::AlreadyFinished, Ja) => (
                "このサインインはすでに完了しています",
                "このタブは閉じてかまいません。",
            ),
            (Self::AlreadyFinished, Ko) => {
                ("이 로그인은 이미 완료되었습니다", "이 탭은 닫아도 됩니다.")
            }
            (Self::NoLongerWaiting, En) => (
                "This sign-in is no longer waiting",
                "A newer sign-in replaced it. Close this tab and use the newest one.",
            ),
            (Self::NoLongerWaiting, ZhCn) => (
                "这次登录已不再等待",
                "它已被更新的登录取代。请关掉这个页面，使用最新的那次。",
            ),
            (Self::NoLongerWaiting, Ja) => (
                "このサインインはもう待機していません",
                "新しいサインインに置き換えられました。このタブを閉じて、最新のものを使ってください。",
            ),
            (Self::NoLongerWaiting, Ko) => (
                "이 로그인은 더 이상 대기하지 않습니다",
                "더 새로운 로그인으로 대체되었습니다. 이 탭을 닫고 가장 최근 로그인을 사용하세요.",
            ),
        }
    }

    /// The symbol on the page's card: a check once connected, a grey "i"
    /// when the sign-in ended earlier (which way is not known here), a grey
    /// cross when it was declined or replaced, a red one when it failed.
    fn symbol(self) -> Symbol {
        match self {
            Self::Connected => Symbol::Success,
            Self::AlreadyFinished => Symbol::Finished,
            Self::Denied | Self::NoLongerWaiting => Symbol::Canceled,
            Self::Network
            | Self::Refused
            | Self::TimedOut
            | Self::NotSaved
            | Self::NotThisSignIn => Symbol::Error,
        }
    }

    /// The page's HTML in `language`.
    fn html(self, language: PageLanguage) -> String {
        let (heading, body) = self.text(language);
        Frame {
            language,
            title: "Meshy DCC",
            style: "",
            symbol: self.symbol(),
            heading,
            lead: Some(body),
            body: "",
        }
        .render()
    }

    /// The page in `language`. It cannot be framed.
    fn render(self, language: PageLanguage) -> Response {
        let lang = language.tag();
        let mut response = (self.status(), self.html(language)).into_response();
        let headers = response.headers_mut();
        for (name, value) in [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
            ),
            (header::VARY, "Accept-Language"),
            (header::CONTENT_LANGUAGE, lang),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        response
    }
}

#[cfg(test)]
#[path = "link_page_tests.rs"]
mod page_tests;

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use axum::Json;
    use axum::routing::post;
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;
    use crate::profile::{CloudProfile, Region};
    use crate::token_store::TokenStore;

    struct Issuer {
        url: String,
        token_calls: Arc<AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for Issuer {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// A token endpoint answering `status` and `body`.
    async fn issuer_answering(status: StatusCode, body: serde_json::Value) -> Issuer {
        let token_calls = Arc::new(AtomicUsize::new(0));
        let calls = token_calls.clone();
        let app = Router::new().route(
            "/openapi/oauth/token",
            post(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                let body = body.clone();
                async move { (status, Json(body)) }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Issuer {
            url,
            token_calls,
            server,
        }
    }

    async fn issuer_signing_in() -> Issuer {
        issuer_answering(
            StatusCode::OK,
            json!({
                "access_token": "access-1",
                "refresh_token": "refresh-1",
                "token_type": "Bearer",
                "expires_in": 3600,
                "user_id": "user-1"
            }),
        )
        .await
    }

    fn manager(store: &TokenStore, issuer: &str) -> (AuthManager, OAuthMetadata) {
        let profile = CloudProfile {
            region: Region::Global,
            mcp_resource: format!("{issuer}/mcp"),
            oauth_issuer: issuer.to_string(),
            web_origin: "https://www.meshy.ai".to_string(),
        };
        let metadata = OAuthMetadata::fallback(&profile);
        let auth = AuthManager::new(store.clone(), profile)
            .unwrap()
            .without_env_api_key();
        (auth, metadata)
    }

    /// Start a session reporting its outcome (and whether credentials were
    /// stored by then) on the returned channel.
    async fn start(
        store: &TokenStore,
        issuer: &str,
        ttl: Duration,
    ) -> (LinkSession, mpsc::UnboundedReceiver<(LinkOutcome, bool)>) {
        let (auth, metadata) = manager(store, issuer);
        let (tx, rx) = mpsc::unbounded_channel();
        let probe = store.clone();
        let session = auth
            .start_link(metadata, ttl, move |outcome| {
                let stored = probe.load_credentials().ok().flatten().is_some();
                let _ = tx.send((outcome, stored));
            })
            .await
            .unwrap();
        (session, rx)
    }

    async fn call(session: &LinkSession, pairs: &[(&str, &str)]) -> (u16, String) {
        let mut url = url::Url::parse(&session.params().redirect_uri).unwrap();
        for (key, value) in pairs {
            url.query_pairs_mut().append_pair(key, value);
        }
        let resp = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap();
        (resp.status().as_u16(), resp.text().await.unwrap())
    }

    /// Call the listener as a browser asking for `language` would.
    async fn call_in(
        session: &LinkSession,
        language: &str,
        pairs: &[(&str, &str)],
    ) -> (u16, axum::http::HeaderMap, String) {
        let mut url = url::Url::parse(&session.params().redirect_uri).unwrap();
        for (key, value) in pairs {
            url.query_pairs_mut().append_pair(key, value);
        }
        let resp = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(url)
            .header(header::ACCEPT_LANGUAGE, language)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        (status, headers, resp.text().await.unwrap())
    }

    fn is_b64url_43(value: &str) -> bool {
        value.len() == 43
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }

    #[tokio::test]
    async fn a_link_starts_without_the_network() {
        // Nothing listens at the issuer: starting must not care.
        let closed = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let started = Instant::now();
        let (session, _rx) = start(&store, &closed, LINK_TTL).await;
        assert!(started.elapsed() < Duration::from_secs(1));

        let params = session.params();
        assert!(is_b64url_43(&params.state));
        assert!(is_b64url_43(&params.code_challenge));
        let port = params
            .redirect_uri
            .strip_prefix("http://127.0.0.1:")
            .and_then(|rest| rest.strip_suffix("/callback"))
            .and_then(|port| port.parse::<u16>().ok())
            .unwrap();
        assert!(port > 0);
        assert!(session.remaining() > Duration::from_secs(590));
        assert!(!format!("{params:?}").contains(&params.state));
    }

    /// The browser may give up on the callback page while the code is being
    /// exchanged: the exchange still finishes and the session still ends.
    #[tokio::test]
    async fn a_browser_that_leaves_mid_exchange_still_ends_the_sign_in() {
        let app = Router::new().route(
            "/openapi/oauth/token",
            post(|| async {
                tokio::time::sleep(Duration::from_millis(600)).await;
                Json(json!({
                    "access_token": "access-1",
                    "refresh_token": "refresh-1",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let (session, mut rx) = start(&store, &issuer, LINK_TTL).await;

        let mut url = url::Url::parse(&session.params().redirect_uri).unwrap();
        url.query_pairs_mut()
            .append_pair("code", "c")
            .append_pair("state", &session.params().state)
            .append_pair("iss", &issuer);
        let left = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(100))
            .build()
            .unwrap()
            .get(url)
            .send()
            .await;
        assert!(left.is_err(), "the browser left before the page");

        let (outcome, stored) = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the session ended")
            .unwrap();
        assert!(matches!(outcome, LinkOutcome::SignedIn(_)), "{outcome:?}");
        assert!(stored);
        drop(session);
        server.abort();
    }

    #[tokio::test]
    async fn a_callback_is_checked_state_first_and_the_sign_in_keeps_waiting() {
        let issuer = issuer_signing_in().await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let (session, mut rx) = start(&store, &issuer.url, LINK_TTL).await;
        let state = session.params().state.clone();

        // Wrong or missing state, an error included: 400, nothing used up.
        for pairs in [
            vec![
                ("code", "c"),
                ("state", "nope"),
                ("iss", issuer.url.as_str()),
            ],
            vec![("code", "c"), ("iss", issuer.url.as_str())],
            vec![("error", "access_denied"), ("state", "nope")],
            vec![
                ("code", "c"),
                ("state", &state[..42]),
                ("iss", issuer.url.as_str()),
            ],
            vec![
                ("code", "c"),
                ("state", state.as_str()),
                ("state", state.as_str()),
                ("iss", issuer.url.as_str()),
            ],
        ] {
            let (status, page) = call(&session, &pairs).await;
            assert_eq!(status, 400, "{pairs:?}");
            assert!(page.contains("<title>Meshy DCC</title>"));
        }
        assert!(rx.try_recv().is_err(), "still waiting");
        assert_eq!(issuer.token_calls.load(Ordering::SeqCst), 0);

        // The real callback: exchanged, stored, then reported.
        let (status, page) = call(
            &session,
            &[("code", "c"), ("state", &state), ("iss", &issuer.url)],
        )
        .await;
        assert_eq!(status, 200);
        assert!(page.contains("Meshy account connected"), "{page}");
        assert!(
            page.contains(
                "Imports waiting for this account continue on their own. You can close this tab."
            ),
            "{page}"
        );
        let (outcome, stored_first) = rx.recv().await.unwrap();
        assert!(matches!(outcome, LinkOutcome::SignedIn(_)), "{outcome:?}");
        assert!(stored_first, "credentials are written before the outcome");
        let creds = store.load_credentials().unwrap().unwrap();
        assert_eq!(creds.access_token, "access-1");
        assert_eq!(creds.user_id.as_deref(), Some("user-1"));

        // Used once only: the listener refuses or closes.
        let mut again = url::Url::parse(&session.params().redirect_uri).unwrap();
        again
            .query_pairs_mut()
            .append_pair("code", "c")
            .append_pair("state", &state)
            .append_pair("iss", &issuer.url);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        if let Ok(resp) = client.get(again).send().await {
            assert_eq!(resp.status().as_u16(), 400);
        }
        assert_eq!(issuer.token_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn declining_on_the_authorization_page_is_access_denied() {
        let issuer = issuer_signing_in().await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let (session, mut rx) = start(&store, &issuer.url, LINK_TTL).await;
        let state = session.params().state.clone();
        let (status, page) = call(
            &session,
            &[
                ("error", "access_denied"),
                ("error_description", "<script>LEAK</script>"),
                ("state", &state),
                ("iss", &issuer.url),
            ],
        )
        .await;
        assert_eq!(status, 200);
        assert!(page.contains("Connection cancelled"), "{page}");
        assert!(!page.contains("LEAK"));
        let (outcome, stored) = rx.recv().await.unwrap();
        assert_eq!(outcome.link_error(), Some("access_denied"));
        assert!(!stored);
        assert_eq!(issuer.token_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn another_issuer_or_a_refused_exchange_fails_with_fixed_wording() {
        // The issuer named in the callback is not the one signing in.
        let issuer = issuer_signing_in().await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let (session, mut rx) = start(&store, &issuer.url, LINK_TTL).await;
        let state = session.params().state.clone();
        let (_, page) = call(
            &session,
            &[
                ("code", "c"),
                ("state", &state),
                ("iss", "https://evil.example"),
            ],
        )
        .await;
        assert!(page.contains("did not accept"), "{page}");
        let (outcome, _) = rx.recv().await.unwrap();
        assert_eq!(outcome.link_error(), Some("exchange_failed"));
        assert_eq!(issuer.token_calls.load(Ordering::SeqCst), 0);

        // The token endpoint refuses the code, with words of its own.
        let issuer = issuer_answering(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_grant", "error_description": "<b>LEAK</b>"}),
        )
        .await;
        let (session, mut rx) = start(&store, &issuer.url, LINK_TTL).await;
        let state = session.params().state.clone();
        let (_, page) = call(
            &session,
            &[("code", "c"), ("state", &state), ("iss", &issuer.url)],
        )
        .await;
        assert!(
            page.contains("did not accept") && !page.contains("LEAK"),
            "{page}"
        );
        let (outcome, stored) = rx.recv().await.unwrap();
        assert_eq!(outcome.link_error(), Some("exchange_failed"));
        assert!(!stored);

        // Nothing answers at the token endpoint.
        let closed = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let (session, mut rx) = start(&store, &closed, LINK_TTL).await;
        let state = session.params().state.clone();
        let (_, page) = call(
            &session,
            &[("code", "c"), ("state", &state), ("iss", &closed)],
        )
        .await;
        assert!(page.contains("Could not reach Meshy"), "{page}");
        assert_eq!(
            rx.recv().await.unwrap().0.link_error(),
            Some("exchange_failed")
        );
    }

    /// A sign-in replaced while its save waits for a refresh writes nothing
    /// once the lock is free: the newer sign-in's credentials stay.
    #[tokio::test]
    async fn a_sign_in_replaced_while_waiting_to_save_writes_nothing() {
        let issuer = issuer_signing_in().await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let (session, mut rx) = start(&store, &issuer.url, LINK_TTL).await;
        let refresh = store.acquire_refresh_lock().await.unwrap();

        // The browser comes back and leaves; the exchange runs on, and its
        // save waits for the lock.
        let mut url = url::Url::parse(&session.params().redirect_uri).unwrap();
        url.query_pairs_mut()
            .append_pair("code", "c")
            .append_pair("state", &session.params().state)
            .append_pair("iss", &issuer.url);
        let _ = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap()
            .get(url)
            .send()
            .await;
        assert_eq!(issuer.token_calls.load(Ordering::SeqCst), 1);

        drop(session);
        let (outcome, stored) = rx.recv().await.unwrap();
        assert!(matches!(outcome, LinkOutcome::Cancelled), "{outcome:?}");
        assert!(!stored);
        drop(refresh);
        // The lock is fair: once it is ours again, the save has run.
        let _again = store.acquire_refresh_lock().await.unwrap();
        assert!(store.load_credentials().unwrap().is_none());
    }

    /// A callback that arrives just before the sign-in expires and whose save
    /// waits past expiry writes nothing once the session is replaced.
    #[tokio::test]
    async fn a_sign_in_replaced_after_it_expired_writes_nothing() {
        let issuer = issuer_signing_in().await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let ttl = Duration::from_millis(500);
        let (session, mut rx) = start(&store, &issuer.url, ttl).await;
        let refresh = store.acquire_refresh_lock().await.unwrap();

        let mut url = url::Url::parse(&session.params().redirect_uri).unwrap();
        url.query_pairs_mut()
            .append_pair("code", "c")
            .append_pair("state", &session.params().state)
            .append_pair("iss", &issuer.url);
        let _ = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap()
            .get(url)
            .send()
            .await;
        assert_eq!(issuer.token_calls.load(Ordering::SeqCst), 1);

        // The sign-in expires while its save waits; then a new one replaces it.
        tokio::time::sleep(ttl * 2).await;
        assert!(session.remaining().is_zero());
        assert!(rx.try_recv().is_err(), "ended before its save ran");
        drop(session);
        drop(refresh);

        let (outcome, stored) = rx.recv().await.unwrap();
        assert!(matches!(outcome, LinkOutcome::Cancelled), "{outcome:?}");
        assert!(!stored);
        assert!(store.load_credentials().unwrap().is_none());
    }

    #[tokio::test]
    async fn an_unanswered_link_expires_and_a_dropped_one_is_cancelled() {
        let issuer = issuer_signing_in().await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());

        let (session, mut rx) = start(&store, &issuer.url, Duration::from_millis(200)).await;
        let (outcome, _) = rx.recv().await.unwrap();
        assert_eq!(outcome.link_error(), Some("expired"));
        assert!(session.remaining().is_zero());

        let (session, mut rx) = start(&store, &issuer.url, LINK_TTL).await;
        let redirect_uri = session.params().redirect_uri.clone();
        drop(session);
        let (outcome, _) = rx.recv().await.unwrap();
        assert!(matches!(outcome, LinkOutcome::Cancelled), "{outcome:?}");
        assert_eq!(outcome.link_error(), None);
        // The listener is gone.
        let refused = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(redirect_uri)
            .send()
            .await;
        assert!(refused.is_err());
    }

    const PAGES: [Page; 9] = [
        Page::Connected,
        Page::Denied,
        Page::Network,
        Page::Refused,
        Page::TimedOut,
        Page::NotSaved,
        Page::NotThisSignIn,
        Page::AlreadyFinished,
        Page::NoLongerWaiting,
    ];

    /// Every page is written in each of the four languages, says so in
    /// `lang` and `Content-Language`, and cannot be framed. The connected
    /// page says that imports waiting for the account go on.
    #[test]
    fn every_page_is_written_in_every_language() {
        for page in PAGES {
            let mut seen = std::collections::HashSet::new();
            for language in PageLanguage::ALL {
                let (heading, body) = page.text(language);
                assert!(!heading.is_empty() && !body.is_empty(), "{page:?}");
                assert!(
                    seen.insert(heading),
                    "{page:?} {language:?} repeats a heading"
                );
                let response = page.render(language);
                let headers = response.headers();
                assert_eq!(headers[header::CONTENT_LANGUAGE], language.tag());
                assert_eq!(headers[header::VARY], "Accept-Language");
                assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
                assert!(
                    headers[header::CONTENT_SECURITY_POLICY]
                        .to_str()
                        .unwrap()
                        .contains("frame-ancestors 'none'")
                );
            }
        }
        let continues = [
            (
                PageLanguage::En,
                "Imports waiting for this account continue on their own",
            ),
            (
                PageLanguage::ZhCn,
                "等待这个账号的导入会自动继续，可以关掉这个页面",
            ),
            (
                PageLanguage::Ja,
                "このアカウントを待っているインポートは自動的に続行されます",
            ),
            (
                PageLanguage::Ko,
                "이 계정을 기다리던 가져오기는 자동으로 계속됩니다",
            ),
        ];
        for (language, words) in continues {
            assert!(
                Page::Connected.text(language).1.contains(words),
                "{language:?}"
            );
        }
    }

    /// The callback answers in the browser's language: a refused callback
    /// and the connected page alike.
    #[tokio::test]
    async fn the_callback_page_speaks_the_browsers_language() {
        let issuer = issuer_signing_in().await;
        let temp = tempfile::tempdir().unwrap();
        let store = TokenStore::new(temp.path());
        let (session, mut rx) = start(&store, &issuer.url, LINK_TTL).await;
        let state = session.params().state.clone();

        let (status, headers, page) = call_in(
            &session,
            "ja-JP,ja;q=0.9,en;q=0.8",
            &[("code", "c"), ("state", "nope"), ("iss", &issuer.url)],
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(headers[header::CONTENT_LANGUAGE], "ja");
        assert!(page.contains("<html lang=\"ja\">"), "{page}");
        assert!(
            page.contains("Meshy DCC が待っているサインインではありません"),
            "{page}"
        );

        let (status, headers, page) = call_in(
            &session,
            "zh-CN,zh;q=0.9",
            &[("code", "c"), ("state", &state), ("iss", &issuer.url)],
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(headers[header::CONTENT_LANGUAGE], "zh-CN");
        assert!(page.contains("已连接 Meshy 账号"), "{page}");
        assert!(
            page.contains("等待这个账号的导入会自动继续，可以关掉这个页面。"),
            "{page}"
        );
        let (outcome, _) = rx.recv().await.unwrap();
        assert!(matches!(outcome, LinkOutcome::SignedIn(_)), "{outcome:?}");
    }
}
