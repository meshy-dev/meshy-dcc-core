//! The callback pages as the browser gets them: their golden copies, what
//! they show, that they load nothing, and the headers they answer with.

use std::path::Path;

use super::*;

const GOLDEN_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/callback-page");

/// Every page with the name of its golden copy.
const PAGES: [(Page, &str); 9] = [
    (Page::Connected, "connected"),
    (Page::Denied, "denied"),
    (Page::Network, "network"),
    (Page::Refused, "refused"),
    (Page::TimedOut, "timed-out"),
    (Page::NotSaved, "not-saved"),
    (Page::NotThisSignIn, "not-this-sign-in"),
    (Page::AlreadyFinished, "already-finished"),
    (Page::NoLongerWaiting, "no-longer-waiting"),
];

/// The symbol class and the status `page` should answer with. Every page
/// is named, so a new one does not build until it is added here, and to
/// `PAGES` above.
fn expected(page: Page) -> (&'static str, u16) {
    match page {
        Page::Connected => ("success", 200),
        Page::Denied => ("canceled", 200),
        Page::Network | Page::Refused | Page::TimedOut | Page::NotSaved => ("error", 200),
        Page::NotThisSignIn => ("error", 400),
        Page::AlreadyFinished => ("finished", 400),
        Page::NoLongerWaiting => ("canceled", 410),
    }
}

/// `PAGES` lists each page once.
#[test]
fn the_page_list_names_every_page_once() {
    for (i, (page, name)) in PAGES.iter().enumerate() {
        for (other, other_name) in &PAGES[i + 1..] {
            assert_ne!(page, other, "{name} is listed twice");
            assert_ne!(name, other_name, "{name} is listed twice");
        }
    }
}

/// Compare `actual` with the golden page `name`, or rewrite it when
/// `UPDATE_CALLBACK_PAGE` is set.
fn assert_golden(name: &str, actual: &str) {
    let path = Path::new(GOLDEN_DIR).join(name);
    if std::env::var_os("UPDATE_CALLBACK_PAGE").is_some() {
        std::fs::create_dir_all(GOLDEN_DIR).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{}: {err}; run with UPDATE_CALLBACK_PAGE=1", path.display()));
    assert_eq!(
        actual, expected,
        "the page {name} changed; run with UPDATE_CALLBACK_PAGE=1 to accept it"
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

/// Every page in English, and the connected page in each language: golden,
/// so any word or element added to them shows up here.
#[test]
fn every_callback_page_matches_its_golden_copy() {
    for (page, name) in PAGES {
        assert_golden(&format!("{name}-en.html"), &page.html(PageLanguage::En));
    }
    for language in PageLanguage::ALL {
        assert_golden(
            &format!("connected-{}.html", language.tag()),
            &Page::Connected.html(language),
        );
    }
}

/// Each page shows its symbol, heading and sentence, and nothing else: no
/// form, button or link, and no words but its own.
#[test]
fn each_callback_page_shows_its_symbol_and_words_only() {
    for (page, _) in PAGES {
        let (symbol, _) = expected(page);
        for language in PageLanguage::ALL {
            let (heading, body) = page.text(language);
            let html = page.html(language);
            assert!(html.contains(&format!("<html lang=\"{}\">", language.tag())));
            assert!(
                html.contains(&format!("<div class=\"symbol {symbol}\">")),
                "{html}"
            );
            assert!(html.contains(&format!("<h1>{heading}</h1>")), "{html}");
            assert!(
                html.contains(&format!("<p class=\"lead\">{body}</p>")),
                "{html}"
            );
            assert_eq!(
                text_nodes(&html),
                ["DCC", heading, body],
                "{page:?} {language:?}"
            );
            for needle in ["<form", "<button", "<a ", "href=", "<input"] {
                assert!(!html.contains(needle), "{needle} in {html}");
            }
        }
    }
}

/// The page works offline and under its policy: its one style sheet is in
/// the page, its wordmark and symbol are drawn in the page, and it names
/// nothing to load.
#[test]
fn the_callback_page_loads_nothing_from_elsewhere() {
    for (page, _) in PAGES {
        for language in PageLanguage::ALL {
            let html = page.html(language);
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

/// Every page answers with the same headers, each exactly once: nothing may
/// load but its own style sheet, no page may frame it, none is cached, and
/// it says its language.
#[test]
fn every_callback_page_keeps_its_security_headers() {
    for (page, name) in PAGES {
        let (_, status) = expected(page);
        for language in PageLanguage::ALL {
            let response = page.render(language);
            assert_eq!(response.status().as_u16(), status, "{name}");
            let headers = response.headers();
            assert_eq!(headers.len(), 8, "{name}: {headers:?}");
            for (header, value) in [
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
                (header::CONTENT_LANGUAGE, language.tag()),
            ] {
                let values: Vec<_> = headers.get_all(&header).iter().collect();
                assert_eq!(values, [value], "{name}: {header}");
            }
        }
    }
}
