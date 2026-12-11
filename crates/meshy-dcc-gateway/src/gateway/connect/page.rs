//! The HTML of the connect page. Every word is fixed here, in the four
//! languages of the management page. Besides that wording the page shows
//! only the region the account is on and, for each import waiting for an
//! account, the name its request gave it and the application it goes to:
//! nothing from Meshy or the network, and never a user ID.

use meshy_dcc_cloud::{PageLanguage, Region};

use crate::gateway::account::{AccountState, AccountView};
use crate::gateway::import::AwaitingImport;

use super::SIGN_IN_PATH;

/// The page's wording in one language.
pub(super) struct Texts {
    pub title: &'static str,
    pub signed_out: &'static str,
    pub signed_in_global: &'static str,
    pub signed_in_cn: &'static str,
    pub reauth: &'static str,
    pub replaces: &'static str,
    pub connect: &'static str,
    pub waiting: &'static str,
    pub not_linked: &'static str,
    pub reauth_required: &'static str,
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
    signed_out: "Meshy DCC on this computer is not connected to a Meshy account.",
    signed_in_global: "Meshy DCC on this computer is connected to a Meshy account on meshy.ai.",
    signed_in_cn: "Meshy DCC on this computer is connected to a Meshy account on meshy.cn.",
    reauth: "The Meshy account sign-in of Meshy DCC on this computer is no longer valid. Connect it again.",
    replaces: "Connecting an account replaces the current sign-in on this computer. The Meshy DCC window and the command line switch to the new account too.",
    connect: "Connect Meshy account",
    waiting: "Imports waiting for an account",
    not_linked: "Imports once a Meshy account is connected",
    reauth_required: "Imports once you connect again",
    mismatch: "Sent from another Meshy account. Imports once that account is connected",
    unnamed: "Meshy model",
    cancel: "Cancel",
    not_cancelled: "That import was not cancelled: it is no longer waiting for an account.",
    invalid_title: "This link is not valid",
    invalid_body: "Open the connect page again from the Meshy website.",
    failed_title: "Could not start connecting",
    failed_body: "Meshy DCC could not start the sign-in. Go back and try again.",
    back: "Back",
};

const ZH_CN: Texts = Texts {
    title: "连接 Meshy 账号",
    signed_out: "本机的 Meshy DCC 还没有连接 Meshy 账号。",
    signed_in_global: "本机的 Meshy DCC 已连接 meshy.ai 的 Meshy 账号。",
    signed_in_cn: "本机的 Meshy DCC 已连接 meshy.cn 的 Meshy 账号。",
    reauth: "本机 Meshy DCC 的 Meshy 账号登录已失效，需要重新连接。",
    replaces: "连接新账号会替换本机当前的登录，Meshy DCC 窗口和命令行也会换成新账号。",
    connect: "连接 Meshy 账号",
    waiting: "等待账号的导入",
    not_linked: "连接 Meshy 账号后会自动导入",
    reauth_required: "重新连接后会自动导入",
    mismatch: "从另一个 Meshy 账号发送，连接那个账号后会自动导入",
    unnamed: "Meshy 模型",
    cancel: "取消",
    not_cancelled: "这个导入没有取消：它已经不在等待账号了。",
    invalid_title: "链接无效",
    invalid_body: "请从 Meshy 网站重新打开连接页。",
    failed_title: "没能开始连接",
    failed_body: "Meshy DCC 没能发起登录。请返回后重试。",
    back: "返回",
};

const JA: Texts = Texts {
    title: "Meshy アカウントを接続",
    signed_out: "このコンピューターの Meshy DCC は Meshy アカウントに接続されていません。",
    signed_in_global: "このコンピューターの Meshy DCC は meshy.ai の Meshy アカウントに接続されています。",
    signed_in_cn: "このコンピューターの Meshy DCC は meshy.cn の Meshy アカウントに接続されています。",
    reauth: "このコンピューターの Meshy DCC の Meshy アカウントへのサインインは無効になりました。もう一度接続してください。",
    replaces: "アカウントを接続すると、このコンピューターの現在のサインインが置き換えられます。Meshy DCC のウィンドウとコマンドラインも新しいアカウントに切り替わります。",
    connect: "Meshy アカウントを接続",
    waiting: "アカウントを待っているインポート",
    not_linked: "Meshy アカウントを接続すると自動的にインポートされます",
    reauth_required: "もう一度接続すると自動的にインポートされます",
    mismatch: "別の Meshy アカウントから送信されました。そのアカウントを接続すると自動的にインポートされます",
    unnamed: "Meshy モデル",
    cancel: "キャンセル",
    not_cancelled: "このインポートはキャンセルされていません。すでにアカウントを待っていません。",
    invalid_title: "このリンクは無効です",
    invalid_body: "Meshy の Web サイトから接続ページをもう一度開いてください。",
    failed_title: "接続を開始できませんでした",
    failed_body: "Meshy DCC はサインインを開始できませんでした。戻ってもう一度お試しください。",
    back: "戻る",
};

const KO: Texts = Texts {
    title: "Meshy 계정 연결",
    signed_out: "이 컴퓨터의 Meshy DCC가 Meshy 계정에 연결되어 있지 않습니다.",
    signed_in_global: "이 컴퓨터의 Meshy DCC가 meshy.ai의 Meshy 계정에 연결되어 있습니다.",
    signed_in_cn: "이 컴퓨터의 Meshy DCC가 meshy.cn의 Meshy 계정에 연결되어 있습니다.",
    reauth: "이 컴퓨터의 Meshy DCC의 Meshy 계정 로그인이 더 이상 유효하지 않습니다. 다시 연결하세요.",
    replaces: "계정을 연결하면 이 컴퓨터의 현재 로그인이 대체됩니다. Meshy DCC 창과 명령줄도 새 계정으로 바뀝니다.",
    connect: "Meshy 계정 연결",
    waiting: "계정을 기다리는 가져오기",
    not_linked: "Meshy 계정을 연결하면 자동으로 가져옵니다",
    reauth_required: "다시 연결하면 자동으로 가져옵니다",
    mismatch: "다른 Meshy 계정에서 보냈습니다. 그 계정을 연결하면 자동으로 가져옵니다",
    unnamed: "Meshy 모델",
    cancel: "취소",
    not_cancelled: "이 가져오기는 취소되지 않았습니다. 이미 계정을 기다리고 있지 않습니다.",
    invalid_title: "유효하지 않은 링크입니다",
    invalid_body: "Meshy 웹사이트에서 연결 페이지를 다시 여세요.",
    failed_title: "연결을 시작할 수 없습니다",
    failed_body: "Meshy DCC가 로그인을 시작하지 못했습니다. 돌아가서 다시 시도하세요.",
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

/// The page's look, after Meshy's design tokens (named as they are there):
/// dark first, with the light values when the system asks for them. The
/// page loads no font: it uses Inter when this computer has it, else the
/// system's. No CJK font is named, so the browser picks one for the page's
/// language.
const STYLE: &str = ":root{color-scheme:dark;\
--bg-strong:#0e0e0e;--bg-base:#181818;--bg-sub:#1e1e1e;\
--bg-translucent:#ffffff0d;--bg-translucent-strong:#ffffff1a;--bg-translucent-strongest:#ffffff33;\
--label-title:#fff;--label-base:#dedede;--label-soft:#9b9b9b;--label-muted:#696969;\
--accent-base:#c5f955;--accent-base-hover:#a8e328;--accent-label:#000;\
--success-highlight:#69ee77;--warning-highlight:#f5ad57;--warning-border:#68461d;\
--warning-bg:#282119;--shadow-lg:0 12px 24px rgba(0,0,0,.2),0 4px 16px rgba(0,0,0,.12)}\
@media (prefers-color-scheme:light){:root{color-scheme:light;\
--bg-strong:#fff;--bg-base:#fbfbfb;--bg-sub:#f8f8f8;\
--bg-translucent:#0000000d;--bg-translucent-strong:#0000001a;--bg-translucent-strongest:#00000026;\
--label-title:#000;--label-base:#2e2e2e;--label-soft:#5b5b5b;--label-muted:#757575;\
--accent-base:#beef54;--accent-base-hover:#b1ed30;\
--success-highlight:#2bbf3a;--warning-highlight:#ffca2e;--warning-border:#f5e3ac;\
--warning-bg:#fdf9f0;--shadow-lg:0 12px 24px rgba(0,0,0,.12),0 4px 16px rgba(0,0,0,.02)}}\
*{box-sizing:border-box}\
body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;\
padding:24px 16px;background:var(--bg-strong);color:var(--label-base);\
font:400 14px/20px Inter,-apple-system,BlinkMacSystemFont,\"Segoe UI\",Roboto,\
\"Helvetica Neue\",Arial,sans-serif;-webkit-font-smoothing:antialiased}\
main{width:100%;max-width:30rem;padding:24px;background:var(--bg-base);\
border:1px solid var(--bg-translucent);border-radius:24px;box-shadow:var(--shadow-lg)}\
main>:last-child{margin-bottom:0}\
.brand{display:flex;align-items:center;gap:8px;margin:0 0 24px;color:var(--label-title);\
font-weight:600}\
.brand svg{flex:none;width:28px;height:28px}\
h1{margin:0 0 16px;color:var(--label-title);font-size:24px;line-height:32px;font-weight:600}\
h2{margin:24px 0 8px;color:var(--label-title);font-size:14px;line-height:20px;font-weight:600}\
p{margin:0 0 16px}\
.status,.notice{display:flex;gap:12px;align-items:flex-start;padding:12px 16px;\
border:1px solid var(--bg-translucent);border-radius:12px;background:var(--bg-sub)}\
.status::before,.notice::before{content:\"\";flex:none;width:8px;height:8px;margin-top:6px;\
border-radius:999px;background:var(--label-muted)}\
.status.signed-in::before{background:var(--success-highlight)}\
.status.reauth,.notice{border-color:var(--warning-border);background:var(--warning-bg)}\
.status.reauth::before,.notice::before{background:var(--warning-highlight)}\
.note{margin-top:-8px;color:var(--label-soft);font-size:12px;line-height:16px}\
form{margin:0}\
button,.button{display:inline-flex;align-items:center;justify-content:center;height:40px;\
padding:0 16px;border:0;border-radius:12px;background:var(--accent-base);\
color:var(--accent-label);font:inherit;font-weight:600;text-decoration:none;cursor:pointer;\
transition:background-color .2s cubic-bezier(.25,1,.5,1)}\
button:hover,.button:hover{background:var(--accent-base-hover)}\
button:focus-visible,.button:focus-visible{outline:2px solid var(--label-title);\
outline-offset:2px}\
main>form button,.button{width:100%}\
button.secondary{height:28px;padding:0 10px;border-radius:8px;\
background:var(--bg-translucent-strong);color:var(--label-base);font-size:12px;\
line-height:16px;font-weight:500}\
button.secondary:hover{background:var(--bg-translucent-strongest)}\
ul{list-style:none;margin:0;padding:0;border:1px solid var(--bg-translucent);\
border-radius:16px;background:var(--bg-sub);overflow:hidden}\
li{display:flex;gap:12px;align-items:center;justify-content:space-between;padding:12px 16px}\
li+li{border-top:1px solid var(--bg-translucent-strong)}\
li strong{display:block;color:var(--label-title);font-weight:600;overflow-wrap:anywhere}\
li span{display:block;margin-top:2px;color:var(--label-soft);font-size:12px;line-height:16px}\
li form{flex:none}\
@media (max-width:30rem){body{display:block;padding:0}\
main{max-width:none;min-height:100vh;padding:24px 16px;border:0;border-radius:0;\
box-shadow:none}\
button.secondary{height:32px;padding:0 12px}}";

/// Meshy's logo, drawn in the page: an image the page loaded would need a
/// looser policy.
const LOGO: &str = include_str!("meshy-icon.svg");

/// A whole page: `title` in the head and `body` in `<main>`.
fn document(language: PageLanguage, title: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"{lang}\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n\
         <title>{title} · Meshy DCC</title>\n<style>{STYLE}</style>\n</head>\n<body>\n<main>\n\
         <p class=\"brand\">{logo}Meshy DCC</p>\n<h1>{title}</h1>\n{body}</main>\n\
         </body>\n</html>\n",
        lang = language.tag(),
        logo = LOGO.trim_end(),
    )
}

/// The page for a link whose `region` is missing or not exactly `global` or
/// `cn`: no button.
pub(super) fn invalid_link(language: PageLanguage) -> String {
    let t = texts(language);
    document(
        language,
        t.invalid_title,
        &format!("<p>{}</p>\n", t.invalid_body),
    )
}

/// The page when a sign-in could not be started, with a way back.
pub(super) fn sign_in_failed(language: PageLanguage, region: Region) -> String {
    let t = texts(language);
    document(
        language,
        t.failed_title,
        &format!(
            "<p>{}</p>\n<p><a class=\"button\" href=\"{}\">{}</a></p>\n",
            t.failed_body,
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
    let (status, tone) = match (account.state, account.region) {
        (AccountState::SignedIn, Some(Region::Cn)) => (t.signed_in_cn, "signed-in"),
        (AccountState::SignedIn, _) => (t.signed_in_global, "signed-in"),
        (AccountState::ReauthRequired, _) => (t.reauth, "reauth"),
        (AccountState::SignedOut, _) => (t.signed_out, "signed-out"),
    };
    body.push_str(&format!("<p class=\"status {tone}\">{status}</p>\n"));
    if account.state == AccountState::SignedIn {
        body.push_str(&format!("<p class=\"note\">{}</p>\n", t.replaces));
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
            let issue = match import.account_issue.as_str() {
                "account_reauth_required" => t.reauth_required,
                "account_mismatch" => t.mismatch,
                _ => t.not_linked,
            };
            body.push_str(&format!(
                "<li><div><strong>{name}</strong><span>{application} · {issue}</span></div>\
                 <form method=\"post\" action=\"{action}\">{region_field}\
                 <button type=\"submit\" class=\"secondary\">{cancel}</button></form></li>\n",
                action = escape(&super::cancel_path(&import.job_id)),
                cancel = t.cancel,
            ));
        }
        body.push_str("</ul>\n");
    }
    document(language, t.title, &body)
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
