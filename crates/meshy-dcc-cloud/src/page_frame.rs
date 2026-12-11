//! The look of the pages Meshy DCC serves to the browser itself: the
//! connect page and the sign-in callback pages, in Meshy's sign-in look.
//! Each page is one card under Meshy's wordmark, on a dark backdrop with a
//! faint grid and lime light. A page loads nothing: its one style sheet is
//! in the page and its pictures are drawn in it, so it works offline under
//! a policy that allows only inline style.

use crate::PageLanguage;

/// The shared style sheet, after Meshy's design tokens (named as they are
/// there). Dark only, as Meshy's sign-in pages are. The page loads no font:
/// it uses Inter when this computer has it, else the system's. No CJK font
/// is named, so the browser picks one for the page's language.
const STYLE: &str = ":root{color-scheme:dark;\
--bg-strong:#0e0e0e;--bg-base:#181818;--bg-sub:#1e1e1e;--bg-base-hover:#262626;\
--bg-shade:#303030;--bg-border:#3f3f3f;\
--label-title:#fff;--label-base:#dedede;--label-soft:#9b9b9b;--label-muted:#696969;\
--accent-base:#c5f955;--accent-bg:#c5f95526;--success-highlight:#69ee77;\
--warning-highlight:#f5ad57;--warning-border:#68461d;--warning-bg:#282119;\
--error-highlight:#f55959;--error-border:#664343;--error-bg:#292222}\
*{box-sizing:border-box}\
html{background:var(--bg-strong)}\
body{position:relative;isolation:isolate;margin:0;min-height:100vh;min-height:100svh;\
display:flex;flex-direction:column;align-items:center;justify-content:center;\
padding:40px 20px;\
background:radial-gradient(ellipse 85% 65% at 50% 0%,var(--accent-bg),transparent 75%),\
radial-gradient(ellipse 440px 380px at 50% 42%,#c5f95508,transparent),var(--bg-strong);\
color:var(--label-base);\
font:400 14px/1.625 Inter,-apple-system,BlinkMacSystemFont,\"Segoe UI\",Roboto,\
\"Helvetica Neue\",Arial,sans-serif;-webkit-font-smoothing:antialiased}\
body::before{content:\"\";position:absolute;inset:0;z-index:-1;pointer-events:none;\
opacity:.4;background-image:linear-gradient(to right,var(--bg-border) 1px,transparent 1px),\
linear-gradient(to bottom,var(--bg-border) 1px,transparent 1px);\
background-position:center top;background-size:56px 56px;\
-webkit-mask-image:linear-gradient(to bottom,#000,transparent 85%);\
mask-image:linear-gradient(to bottom,#000,transparent 85%)}\
p{margin:0}\
.brand{display:flex;align-items:center;justify-content:center;gap:10px;margin:0 0 32px}\
.brand svg{display:block;flex:none;width:144px;height:60px}\
.brand span{padding:2px 8px;border:1px solid #c5f95533;border-radius:8px;\
background:#c5f9550d;color:var(--accent-base);font-size:13px;line-height:20px;\
font-weight:600;letter-spacing:.08em}\
main{width:100%;max-width:440px;border:1px solid var(--bg-shade);border-radius:28px;\
background:radial-gradient(ellipse 90% 260px at 50% 0%,#c5f9550b,transparent),var(--bg-sub);\
box-shadow:inset 0 1px 0 #ffffff0f,0 24px 80px #00000040}\
.head{padding:36px 36px 0;text-align:center}\
.head:last-child{padding-bottom:36px}\
.body{padding:28px 36px 36px}\
.symbol{display:flex;align-items:center;justify-content:center;width:56px;height:56px;\
margin:0 auto;border:1px solid #c5f95533;border-radius:18px;background:#c5f9550d;\
color:var(--accent-base)}\
.symbol.error{border-color:var(--error-border);background:var(--error-bg);\
color:var(--error-highlight)}\
.symbol.canceled,.symbol.finished{border-color:var(--bg-border);\
background:var(--bg-base-hover);color:var(--label-soft)}\
h1{margin:24px 0 0;color:var(--label-title);font-size:24px;line-height:1.25;\
font-weight:600;letter-spacing:-.025em;text-wrap:balance}\
:is(:lang(zh),:lang(ja),:lang(ko)) h1{letter-spacing:0}\
.lead{margin-top:12px;color:var(--label-soft);text-wrap:pretty}\
@media (max-width:767px){.head{padding:32px 24px 0}.head:last-child{padding-bottom:32px}\
.body{padding:28px 24px 32px}}";

/// Meshy's wordmark, drawn in the page: an image the page loaded would need
/// a looser policy.
const WORDMARK: &str = include_str!("meshy-wordmark.svg");

/// What the symbol at the top of a card shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Symbol {
    /// A plug: the page connects an account.
    Connect,
    /// A check mark: the account is connected.
    Success,
    /// A grey cross: nothing happened, or this sign-in was replaced.
    Canceled,
    /// A grey "i" in a circle: done earlier, however it ended.
    Finished,
    /// A red cross: something went wrong.
    Error,
}

impl Symbol {
    fn class(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Success => "success",
            Self::Canceled => "canceled",
            Self::Finished => "finished",
            Self::Error => "error",
        }
    }

    /// The glyph, drawn with strokes in the symbol's colour.
    fn glyph(self) -> &'static str {
        match self {
            Self::Connect => {
                "<svg viewBox=\"0 0 24 24\" width=\"28\" height=\"28\" fill=\"none\" \
                 stroke=\"currentColor\" stroke-width=\"1.7\" stroke-linecap=\"round\" \
                 stroke-linejoin=\"round\" aria-hidden=\"true\" focusable=\"false\">\
                 <path d=\"M9 3v4M15 3v4M6 7h12v3a6 6 0 0 1-12 0zM12 16v5\"/></svg>"
            }
            Self::Success => {
                "<svg viewBox=\"0 0 24 24\" width=\"30\" height=\"30\" fill=\"none\" \
                 stroke=\"currentColor\" stroke-width=\"2\" stroke-linecap=\"round\" \
                 stroke-linejoin=\"round\" aria-hidden=\"true\" focusable=\"false\">\
                 <path d=\"M5 12.5l4.5 4.5L19 7.5\"/></svg>"
            }
            // Not a check: the earlier sign-in may have been declined.
            Self::Finished => {
                "<svg viewBox=\"0 0 24 24\" width=\"28\" height=\"28\" fill=\"none\" \
                 stroke=\"currentColor\" stroke-width=\"1.7\" stroke-linecap=\"round\" \
                 stroke-linejoin=\"round\" aria-hidden=\"true\" focusable=\"false\">\
                 <path d=\"M3 12a9 9 0 1 0 18 0a9 9 0 1 0-18 0M12 8h.01M11 12h1v4h1\"/></svg>"
            }
            Self::Canceled | Self::Error => {
                "<svg viewBox=\"0 0 24 24\" width=\"28\" height=\"28\" fill=\"none\" \
                 stroke=\"currentColor\" stroke-width=\"1.7\" stroke-linecap=\"round\" \
                 stroke-linejoin=\"round\" aria-hidden=\"true\" focusable=\"false\">\
                 <path d=\"M7 7l10 10M17 7L7 17\"/></svg>"
            }
        }
    }
}

/// One page: what goes in its head and in its card. Every string is HTML,
/// already escaped where it needs to be.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    pub language: PageLanguage,
    /// The title of the browser tab.
    pub title: &'a str,
    /// The page's own style rules, after the shared ones.
    pub style: &'a str,
    pub symbol: Symbol,
    pub heading: &'a str,
    /// The sentence under the heading, if any.
    pub lead: Option<&'a str>,
    /// What the card holds under its heading: empty for nothing.
    pub body: &'a str,
}

impl Frame<'_> {
    /// The whole page.
    #[must_use]
    pub fn render(&self) -> String {
        let lead = self
            .lead
            .map(|lead| format!("<p class=\"lead\">{lead}</p>\n"))
            .unwrap_or_default();
        let body = if self.body.is_empty() {
            String::new()
        } else {
            format!("<div class=\"body\">\n{}</div>\n", self.body)
        };
        format!(
            "<!doctype html>\n<html lang=\"{lang}\">\n<head>\n<meta charset=\"utf-8\">\n\
             <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n\
             <title>{title}</title>\n<style>{STYLE}{style}</style>\n</head>\n<body>\n\
             <p class=\"brand\">{wordmark}<span>DCC</span></p>\n<main>\n<div class=\"head\">\n\
             <div class=\"symbol {class}\">{glyph}</div>\n<h1>{heading}</h1>\n{lead}</div>\n\
             {body}</main>\n</body>\n</html>\n",
            lang = self.language.tag(),
            title = self.title,
            style = self.style,
            wordmark = WORDMARK.trim_end(),
            class = self.symbol.class(),
            glyph = self.symbol.glyph(),
            heading = self.heading,
        )
    }
}
