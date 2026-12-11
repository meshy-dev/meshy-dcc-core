//! The HTML of the connect page. Every word is fixed here, in the four
//! languages of the management page. Besides that wording the page shows
//! only the region the account is on and, for each import waiting for an
//! account, the name its request gave it and the application it goes to:
//! nothing from Meshy or the network, and never a user ID.

use meshy_dcc_cloud::page_frame::{Frame, Symbol};
use meshy_dcc_cloud::{PageLanguage, Region};

use crate::gateway::account::{AccountState, AccountView};
use crate::gateway::import::AwaitingImport;

use super::SIGN_IN_PATH;

/// The page's wording in one language. Each state says only what the
/// person needs to decide: a signed-out page has no status line (its title
/// says it), and a waiting import names its application, adding why only
/// when it came from another account.
pub(super) struct Texts {
    pub title: &'static str,
    pub signed_in_global: &'static str,
    pub signed_in_cn: &'static str,
    pub reauth: &'static str,
    pub replaces: &'static str,
    pub connect: &'static str,
    pub waiting: &'static str,
    pub mismatch: &'static str,
    pub unnamed: &'static str,
    pub cancel: &'static str,
    pub not_cancelled: &'static str,
    pub invalid_title: &'static str,
    pub invalid_body: &'static str,
    pub failed_title: &'static str,
    pub failed_body: &'static str,
    pub back: &'static str,
}

const EN: Texts = Texts {
    title: "Connect your Meshy account",
    signed_in_global: "Connected to a Meshy account on meshy.ai.",
    signed_in_cn: "Connected to a Meshy account on meshy.cn.",
    reauth: "The Meshy sign-in on this computer is no longer valid.",
    replaces: "Connecting another account replaces it for all of Meshy DCC on this computer.",
    connect: "Connect",
    waiting: "Imports waiting for an account",
    mismatch: "Sent from another Meshy account. Imports once that account is connected",
    unnamed: "Meshy model",
    cancel: "Cancel",
    not_cancelled: "That import was not cancelled: it is no longer waiting for an account.",
    invalid_title: "This link is not valid",
    invalid_body: "Open the connect page again from the Meshy website.",
    failed_title: "Could not start connecting",
    failed_body: "Go back and try again.",
    back: "Back",
};

const ZH_CN: Texts = Texts {
    title: "连接 Meshy 账号",
    signed_in_global: "已连接 meshy.ai 的 Meshy 账号。",
    signed_in_cn: "已连接 meshy.cn 的 Meshy 账号。",
    reauth: "本机的 Meshy 登录已失效。",
    replaces: "连接其他账号会替换本机整个 Meshy DCC 的登录。",
    connect: "连接",
    waiting: "等待账号的导入",
    mismatch: "从另一个 Meshy 账号发送，连接那个账号后会自动导入",
    unnamed: "Meshy 模型",
    cancel: "取消",
    not_cancelled: "这个导入没有取消：它已经不在等待账号了。",
    invalid_title: "链接无效",
    invalid_body: "请从 Meshy 网站重新打开连接页。",
    failed_title: "没能开始连接",
    failed_body: "请返回后重试。",
    back: "返回",
};

const JA: Texts = Texts {
    title: "Meshy アカウントを接続",
    signed_in_global: "meshy.ai の Meshy アカウントに接続しています。",
    signed_in_cn: "meshy.cn の Meshy アカウントに接続しています。",
    reauth: "このコンピューターの Meshy へのサインインは無効になりました。",
    replaces: "別のアカウントを接続すると、このコンピューターの Meshy DCC 全体でこのアカウントが置き換わります。",
    connect: "接続",
    waiting: "アカウントを待っているインポート",
    mismatch: "別の Meshy アカウントから送信されました。そのアカウントを接続すると自動的にインポートされます",
    unnamed: "Meshy モデル",
    cancel: "キャンセル",
    not_cancelled: "このインポートはキャンセルされていません。すでにアカウントを待っていません。",
    invalid_title: "このリンクは無効です",
    invalid_body: "Meshy の Web サイトから接続ページをもう一度開いてください。",
    failed_title: "接続を開始できませんでした",
    failed_body: "戻ってもう一度お試しください。",
    back: "戻る",
};

const KO: Texts = Texts {
    title: "Meshy 계정 연결",
    signed_in_global: "meshy.ai의 Meshy 계정에 연결되어 있습니다.",
    signed_in_cn: "meshy.cn의 Meshy 계정에 연결되어 있습니다.",
    reauth: "이 컴퓨터의 Meshy 로그인이 더 이상 유효하지 않습니다.",
    replaces: "다른 계정을 연결하면 이 컴퓨터의 Meshy DCC 전체에서 이 계정이 대체됩니다.",
    connect: "연결",
    waiting: "계정을 기다리는 가져오기",
    mismatch: "다른 Meshy 계정에서 보냈습니다. 그 계정을 연결하면 자동으로 가져옵니다",
    unnamed: "Meshy 모델",
    cancel: "취소",
    not_cancelled: "이 가져오기는 취소되지 않았습니다. 이미 계정을 기다리고 있지 않습니다.",
    invalid_title: "유효하지 않은 링크입니다",
    invalid_body: "Meshy 웹사이트에서 연결 페이지를 다시 여세요.",
    failed_title: "연결을 시작할 수 없습니다",
    failed_body: "돌아가서 다시 시도하세요.",
    back: "돌아가기",
};

/// The page's wording in `language`.
pub(super) fn texts(language: PageLanguage) -> &'static Texts {
    match language {
        PageLanguage::En => &EN,
        PageLanguage::ZhCn => &ZH_CN,
        PageLanguage::Ja => &JA,
        PageLanguage::Ko => &KO,
    }
}

/// The connect page's own look, on top of the shared one: the account
/// state in a recessed box, a full-width Meshy button, and the imports
/// waiting for an account in a list with a small cancel button each. Its
/// few colours of its own have a light value too.
const STYLE: &str = ":root{--warning-text:var(--warning-highlight);\
--secondary:#9191911f;--secondary-hover:#9191912e;\
--secondary-ring:#ffffff0f;--secondary-ring-hover:#ffffff1f}\
@media (prefers-color-scheme:light){:root{--warning-text:var(--label-base);\
--secondary:#0000000d;--secondary-hover:#0000001a;\
--secondary-ring:#0000001a;--secondary-ring-hover:#00000026}}\
.body>*+*{margin-top:24px}\
.body>h2{margin-top:32px}\
.body>h2+ul{margin-top:12px}\
.notice{padding:12px 16px;border:1px solid var(--warning-border);border-radius:12px;\
background:var(--warning-bg);color:var(--warning-text);overflow-wrap:anywhere}\
.status{padding:14px 16px;border-radius:16px;background:var(--recess);\
color:var(--label-title);text-align:center;text-wrap:pretty}\
.status::before{content:\"\";display:inline-block;width:8px;height:8px;margin:0 8px 1px 0;\
border-radius:50%;background:var(--label-muted);vertical-align:middle}\
.status span{display:block;margin-top:4px;color:var(--label-soft)}\
.status.signed-in::before{background:var(--success-highlight)}\
.status.reauth{border:1px solid var(--warning-border);background:var(--warning-bg);\
color:var(--warning-text)}\
.status.reauth::before{background:var(--warning-highlight)}\
form{margin:0}\
button,.button{display:flex;align-items:center;justify-content:center;width:100%;\
min-height:44px;padding:12px 16px;border:0;border-radius:12px;\
background:linear-gradient(to bottom,#d2ff6f,#b3ff1d);box-shadow:inset 0 1px 0 #fff;\
color:#000;font:inherit;font-size:16px;line-height:20px;font-weight:600;text-align:center;\
text-decoration:none;cursor:pointer;\
transition:filter .5s cubic-bezier(.22,1,.36,1),box-shadow .5s cubic-bezier(.22,1,.36,1)}\
button:hover,.button:hover{background:linear-gradient(to bottom,#c4ff6a,#9aff2e);\
filter:brightness(1.2);box-shadow:inset 0 1px 0 #fff,0 0 8px #a5ff4666}\
button:focus-visible,.button:focus-visible{outline:2px solid var(--label-title);\
outline-offset:2px}\
.button,button.secondary{background:var(--secondary);\
box-shadow:inset 0 0 0 1px var(--secondary-ring);color:var(--label-base);font-weight:500}\
.button:hover,button.secondary:hover{background:var(--secondary-hover);filter:none;\
box-shadow:inset 0 0 0 1px var(--secondary-ring-hover)}\
button.secondary{width:auto;min-height:28px;padding:4px 10px;border-radius:8px;\
font-size:12px;line-height:16px}\
h2{margin:0;color:var(--label-title);font-size:14px;line-height:20px;font-weight:600}\
ul{list-style:none;margin:0;padding:0;border-radius:16px;background:var(--recess)}\
li{display:flex;gap:12px;align-items:center;justify-content:space-between;padding:12px 16px}\
li+li{border-top:1px solid var(--card)}\
li div{min-width:0}\
li strong{display:block;color:var(--label-title);font-weight:500;overflow-wrap:anywhere}\
li span{display:block;margin-top:2px;color:var(--label-soft);font-size:12px;line-height:16px}\
li form{flex:none}\
@media (max-width:30rem){button.secondary{min-height:32px;padding:6px 12px}}";

/// A whole page: `title` in the tab and the card, under it `lead` and
/// `body`.
fn document(
    language: PageLanguage,
    symbol: Symbol,
    title: &str,
    lead: Option<&str>,
    body: &str,
) -> String {
    Frame {
        language,
        title: &format!("{title} · Meshy DCC"),
        style: STYLE,
        symbol,
        heading: title,
        lead,
        body,
    }
    .render()
}

/// The page for a link whose `region` is missing or not exactly `global` or
/// `cn`: no button.
pub(super) fn invalid_link(language: PageLanguage) -> String {
    let t = texts(language);
    document(
        language,
        Symbol::Error,
        t.invalid_title,
        Some(t.invalid_body),
        "",
    )
}

/// The page when a sign-in could not be started, with a way back.
pub(super) fn sign_in_failed(language: PageLanguage, region: Region) -> String {
    let t = texts(language);
    document(
        language,
        Symbol::Error,
        t.failed_title,
        Some(t.failed_body),
        &format!(
            "<a class=\"button\" href=\"{}\">{}</a>\n",
            super::page_url(region),
            t.back,
        ),
    )
}

/// The connect page for `region`: the account state, the button that signs
/// in at `region`, and the imports waiting for an account. `not_cancelled`
/// says that a cancel just pressed found its import no longer waiting.
pub(super) fn connect(
    language: PageLanguage,
    region: Region,
    account: &AccountView,
    waiting: &[AwaitingImport],
    not_cancelled: bool,
) -> String {
    let t = texts(language);
    let region_field = format!(
        "<input type=\"hidden\" name=\"region\" value=\"{}\">",
        region.as_str()
    );
    let mut body = String::new();
    if not_cancelled {
        body.push_str(&format!(
            "<p class=\"notice\" role=\"status\">{}</p>\n",
            t.not_cancelled
        ));
    }
    // Signed out, the title already says what to do: no status line.
    match (account.state, account.region) {
        (AccountState::SignedIn, region) => {
            let status = if region == Some(Region::Cn) {
                t.signed_in_cn
            } else {
                t.signed_in_global
            };
            body.push_str(&format!(
                "<p class=\"status signed-in\">{status} <span>{}</span></p>\n",
                t.replaces
            ));
        }
        (AccountState::ReauthRequired, _) => {
            body.push_str(&format!("<p class=\"status reauth\">{}</p>\n", t.reauth));
        }
        (AccountState::SignedOut, _) => {}
    }
    body.push_str(&format!(
        "<form method=\"post\" action=\"{SIGN_IN_PATH}\">{region_field}\
         <button type=\"submit\">{}</button></form>\n",
        t.connect
    ));
    if !waiting.is_empty() {
        body.push_str(&format!("<h2>{}</h2>\n<ul>\n", t.waiting));
        for import in waiting {
            let name = import
                .name
                .as_deref()
                .map_or_else(|| t.unnamed.to_string(), escape);
            let application =
                escape(meshy_dcc_models::DccName::parse(&import.dcc_type).display_name());
            // The list's heading says they wait for an account; a row adds
            // why only when the import came from another account.
            let detail = if import.account_issue == "account_mismatch" {
                format!("{application} · {}", t.mismatch)
            } else {
                application
            };
            body.push_str(&format!(
                "<li><div><strong>{name}</strong><span>{detail}</span></div>\
                 <form method=\"post\" action=\"{action}\">{region_field}\
                 <button type=\"submit\" class=\"secondary\">{cancel}</button></form></li>\n",
                action = escape(&super::cancel_path(&import.job_id)),
                cancel = t.cancel,
            ));
        }
        body.push_str("</ul>\n");
    }
    document(language, Symbol::Connect, t.title, None, &body)
}

/// `text` as HTML text or a quoted attribute value.
pub(super) fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    escaped
}
