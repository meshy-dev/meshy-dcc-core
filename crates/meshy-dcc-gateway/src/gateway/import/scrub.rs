//! Keep local paths, URLs and secrets out of what the import routes return.

use std::path::Path;

/// `message` with every URL replaced by `<url>`, every absolute path by
/// `<path>`, and every import ticket, API key, bearer token or JWT by
/// `<redacted>`. Whitespace and surrounding punctuation are kept.
#[must_use]
pub(crate) fn scrub_message(message: &str) -> String {
    scrub_with_home(message, dirs::home_dir().as_deref())
}

/// One whitespace-separated word: opening punctuation, the word, closing
/// punctuation and the whitespace after it.
struct Word<'a> {
    lead: &'a str,
    core: &'a str,
    trail: &'a str,
    space: &'a str,
}

impl<'a> Word<'a> {
    fn split(piece: &'a str) -> Self {
        let word = piece.trim_end_matches(char::is_whitespace);
        let space = &piece[word.len()..];
        let start = word
            .find(|c: char| !matches!(c, '"' | '\'' | '(' | '[' | '{' | '<' | '`'))
            .unwrap_or(word.len());
        let (lead, rest) = word.split_at(start);
        let core = rest.trim_end_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | ')' | ']' | '}' | '>' | '`' | ',' | ';' | ':' | '.' | '!' | '?'
            )
        });
        Self {
            lead,
            core,
            trail: &rest[core.len()..],
            space,
        }
    }

    /// Whitespace between two spaces.
    fn is_blank(&self) -> bool {
        self.lead.is_empty() && self.core.is_empty() && self.trail.is_empty()
    }

    /// Where a path starts in this word (`/a`, `key=/a`, `key='/a`), and the
    /// quote that opened it, if any.
    fn path_start(&self) -> Option<(usize, Option<char>)> {
        let quote = |text: &str| text.chars().last().filter(|c| QUOTES.contains(c));
        if looks_like_path(self.core) {
            return Some((0, quote(self.lead)));
        }
        let (key, value) = self.core.split_once(['=', ':'])?;
        let path = value.trim_start_matches(QUOTES);
        if key.is_empty() || !looks_like_path(path) {
            return None;
        }
        let offset = self.core.len() - path.len();
        Some((offset, quote(&self.core[..offset])))
    }

    /// Whether a path may run on through this word, which has no separator.
    fn may_cross(&self) -> bool {
        self.lead.is_empty()
            && self.trail.is_empty()
            && !self.core.contains("://")
            && self.path_start().is_none()
    }

    /// Whether this word may end or go on with a path a space interrupted.
    fn may_join(&self) -> bool {
        self.lead.is_empty() && !self.core.contains("://") && self.path_start().is_none()
    }
}

/// Quotes that may open a path.
const QUOTES: &[char] = &['"', '\'', '`'];

/// Most words a quoted path runs on through before its closing quote.
const QUOTED_WORDS: usize = 16;

/// Most words without a separator an unquoted path crosses to the next part.
const CROSSED_WORDS: usize = 4;

fn scrub_with_home(message: &str, home: Option<&Path>) -> String {
    let message = replace_secrets(&replace_home(message, home));
    let words: Vec<Word<'_>> = message
        .split_inclusive(char::is_whitespace)
        .map(Word::split)
        .collect();
    let mut out = String::with_capacity(message.len());
    let mut i = 0;
    while i < words.len() {
        let word = &words[i];
        out.push_str(word.lead);
        let mut last = i;
        if word.core.contains("://") {
            out.push_str("<url>");
        } else if let Some((offset, quote)) = word.path_start() {
            out.push_str(&word.core[..offset]);
            out.push_str("<path>");
            last = path_end(&words, i, quote);
        } else {
            out.push_str(word.core);
        }
        out.push_str(words[last].trail);
        out.push_str(words[last].space);
        i = last + 1;
    }
    out
}

/// The last word of the path that starts in `words[start]`. A quoted path
/// ends at its closing quote. An unquoted one goes on, across spaces and
/// words without a separator, to a later part with a separator or to a file
/// name, until closing punctuation ends it.
fn path_end(words: &[Word<'_>], start: usize, quote: Option<char>) -> usize {
    if let Some(quote) = quote {
        let closing = words
            .iter()
            .enumerate()
            .skip(start)
            .take(QUOTED_WORDS)
            .find(|(_, word)| word.trail.contains(quote));
        if let Some((end, _)) = closing {
            return end;
        }
    }
    let mut last = start;
    while words[last].trail.is_empty() {
        let ahead: Vec<usize> = (last + 1..words.len())
            .filter(|&j| !words[j].is_blank())
            .take(CROSSED_WORDS)
            .collect();
        let mut next = None;
        let mut file_name = None;
        for (n, &j) in ahead.iter().enumerate() {
            let word = &words[j];
            if !word.may_join() {
                break;
            }
            if word.core.contains(['/', '\\']) {
                next = Some(j);
                break;
            }
            if file_name.is_none() && n < 3 && has_extension(word.core) {
                file_name = Some(j);
            }
            if !word.may_cross() {
                break;
            }
        }
        if next.is_none() && !has_extension(last_component(words[last].core)) {
            next = file_name;
        }
        match next {
            Some(j) => last = j,
            None => break,
        }
    }
    last
}

fn last_component(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

/// Whether `name` ends in a file extension (`.fbx`, `.3mf`).
fn has_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && (1..=5).contains(&ext.len())
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
            && ext.chars().any(|c| c.is_ascii_alphabetic())
    })
}

/// Characters of a ticket, API key or JWT.
fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

/// `message` with `mdt_` import tickets, `msy_` API keys, JWTs (`eyJ…`) and
/// the credential after `Bearer` replaced by `<redacted>`.
fn replace_secrets(message: &str) -> String {
    const REDACTED: &str = "<redacted>";
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    let mut previous: Option<char> = None;
    while let Some(c) = rest.chars().next() {
        let at_word_start = !previous.is_some_and(is_token_char);
        if at_word_start {
            let token_len = rest.find(|c: char| !is_token_char(c)).unwrap_or(rest.len());
            let token = &rest[..token_len];
            let secret = (token.starts_with("mdt_") || token.starts_with("msy_"))
                && token.len() >= 12
                || token.starts_with("eyJ") && token.len() >= 16;
            if secret {
                out.push_str(REDACTED);
                previous = token.chars().last();
                rest = &rest[token_len..];
                continue;
            }
            if token.eq_ignore_ascii_case("bearer") {
                let after = &rest[token_len..];
                let gap = after.len() - after.trim_start_matches([' ', '\t']).len();
                // The credential may be quoted.
                let lead = gap + usize::from(after[gap..].starts_with(['"', '\'']));
                let credential = &after[lead..];
                // A token68 credential (RFC 7235), long enough not to be a word.
                let credential_len = credential
                    .find(|c: char| {
                        !(c.is_ascii_alphanumeric()
                            || matches!(c, '-' | '.' | '_' | '~' | '+' | '/' | '='))
                    })
                    .unwrap_or(credential.len());
                if gap > 0 && credential_len >= 16 {
                    out.push_str(token);
                    out.push_str(&after[..lead]);
                    out.push_str(REDACTED);
                    previous = credential[..credential_len].chars().last();
                    rest = &credential[credential_len..];
                    continue;
                }
            }
        }
        out.push(c);
        previous = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// `message` with the user's home directory written as `~`, in either
/// separator style.
fn replace_home(message: &str, home: Option<&Path>) -> String {
    let Some(home) = home
        .and_then(Path::to_str)
        .map(|home| home.trim_end_matches(['/', '\\']))
        .filter(|home| home.len() > 1)
    else {
        return message.to_string();
    };
    let mut out = message.to_string();
    for variant in [
        home.to_string(),
        home.replace('\\', "/"),
        home.replace('/', "\\"),
    ] {
        let mut replaced = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(at) = rest.find(&variant) {
            let after = &rest[at + variant.len()..];
            // `/Users/ann` is not the start of `/Users/anna` or `/Users/ann.b`.
            let mut next = after.chars();
            let ends = match next.next() {
                None => true,
                Some(c) if c.is_alphanumeric() || matches!(c, '_' | '-') => false,
                Some('.') => !next.next().is_some_and(char::is_alphanumeric),
                Some(_) => true,
            };
            replaced.push_str(&rest[..at]);
            replaced.push_str(if ends { "~" } else { &variant });
            rest = after;
        }
        replaced.push_str(rest);
        out = replaced;
    }
    out
}

fn looks_like_path(word: &str) -> bool {
    let bytes = word.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    drive
        || word.starts_with("\\\\")
        || word.starts_with("~/")
        || word.starts_with("~\\")
        || (word.starts_with('/') && word.len() > 1 && word[1..].contains('/'))
}

/// An imported node name as the routes return it: a name under the user's
/// home directory, `~`, a drive letter or a network share becomes its last
/// component. Other names (including scene paths like `/World/Hero`) stay.
#[cfg(test)]
#[must_use]
pub(crate) fn node_name(name: &str, home: Option<&Path>) -> String {
    let bytes = name.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let under_home = home
        .and_then(|home| home.to_str())
        .filter(|home| home.len() > 1)
        .is_some_and(|home| {
            name.strip_prefix(home)
                .is_some_and(|rest| rest.starts_with(['/', '\\']))
        });
    if drive
        || under_home
        || name.starts_with("~/")
        || name.starts_with("~\\")
        || name.starts_with("\\\\")
    {
        name.rsplit(['/', '\\'])
            .find(|part| !part.is_empty())
            .unwrap_or_default()
            .to_string()
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_lose_urls_and_paths_but_keep_their_words() {
        assert_eq!(
            scrub_message("Texture /tmp/x/a.png was not found."),
            "Texture <path> was not found."
        );
        assert_eq!(
            scrub_message(
                "error sending request for url (https://assets.meshy.ai/a/b.glb?Expires=1): x"
            ),
            "error sending request for url (<url>): x"
        );
        assert_eq!(
            scrub_message("open 'C:\\Users\\me\\a.fbx', then \\\\srv\\share\\b ~/c/d"),
            "open '<path>', then <path> <path>"
        );
        assert_eq!(
            scrub_message("a/b and / alone stay"),
            "a/b and / alone stay"
        );
    }

    #[test]
    fn messages_lose_tickets_keys_and_tokens() {
        let ticket = "mdt_0123456789abcdefghijklmnopqrstuvwxyzABCDEFG";
        let jwt = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiI0MiJ9.c2lnbmF0dXJl";
        for (message, expected) in [
            (
                format!("ticket {ticket} was refused"),
                "ticket <redacted> was refused".to_string(),
            ),
            (
                format!("(ticket='{ticket}')"),
                "(ticket='<redacted>')".to_string(),
            ),
            (
                "key msy_AbCdEf0123456789xyz is invalid".to_string(),
                "key <redacted> is invalid".to_string(),
            ),
            (
                format!("Authorization: Bearer {jwt}, retry"),
                "Authorization: Bearer <redacted>, retry".to_string(),
            ),
            (
                "authorization: bearer opaque+token/value==".to_string(),
                "authorization: bearer <redacted>".to_string(),
            ),
            (
                "Authorization: Bearer \"opaque_1234567890123456\" refused".to_string(),
                "Authorization: Bearer \"<redacted>\" refused".to_string(),
            ),
            (
                "bearer 'opaque+token/value==' refused".to_string(),
                "bearer '<redacted>' refused".to_string(),
            ),
            (format!("token={jwt}"), "token=<redacted>".to_string()),
            (format!("bad {jwt}."), "bad <redacted>".to_string()),
        ] {
            assert_eq!(scrub_message(&message), expected, "{message}");
        }
        // Words that only look alike stay.
        for kept in [
            "mdt_ prefix",
            "use msy_key",
            "Bearer",
            "the Bearer scheme",
            "no bearer token here",
            "summdt_0123456789abcdef",
            "eyJ short",
        ] {
            assert_eq!(scrub_message(kept), kept);
        }
    }

    #[test]
    fn paths_with_spaces_are_removed_whole() {
        let home = Path::new("/Users/John Smith");
        assert_eq!(
            scrub_with_home(
                "Could not read /Users/John Smith/work/a.fbx now",
                Some(home)
            ),
            "Could not read <path> now"
        );
        assert_eq!(
            scrub_with_home("Saved in /Users/John Smith.", Some(home)),
            "Saved in ~."
        );
        assert_eq!(
            scrub_with_home("/Users/John Smithson/x stays apart", Some(home)),
            "<path> stays apart"
        );
        let windows = Path::new("C:\\Users\\John Smith");
        assert_eq!(
            scrub_with_home(
                "Could not read C:\\Users\\John Smith\\AppData\\Local\\x\\model.fbx",
                Some(windows)
            ),
            "Could not read <path>"
        );
        assert_eq!(
            scrub_with_home("Missing D:\\Art Files\\Hero Skin\\base.png; skipped", None),
            "Missing <path>; skipped"
        );
        assert_eq!(
            scrub_with_home("open 'C:\\a b\\c.fbx' and use a/b", None),
            "open '<path>' and use a/b"
        );
    }

    #[test]
    fn key_value_and_spaced_paths_leave_nothing_behind() {
        let home = Path::new("/Users/alice");
        let cases = [
            ("failed path=/Users/alice/work/a.fbx", "failed path=<path>"),
            ("failed path=C:\\work\\a.fbx now", "failed path=<path> now"),
            ("file='~/a b/c.fbx' gone", "file='<path>' gone"),
            (
                "open '/Users/alice/Documents/My Secret Client/Stone Golem.fbx' failed",
                "open '<path>' failed",
            ),
            (
                "Could not open C:\\Program Files\\Adobe\\Adobe Substance 3D Painter\\orb.spp",
                "Could not open <path>",
            ),
            (
                "/Users/alice/My Docs/Stone Golem.fbx was not found",
                "<path> was not found",
            ),
            (
                "Missing D:\\Art   Files\\x.png, skipped",
                "Missing <path>, skipped",
            ),
            (
                "Texture /tmp/x/a.png was not found.",
                "Texture <path> was not found.",
            ),
        ];
        for (message, scrubbed) in cases {
            assert_eq!(scrub_with_home(message, Some(home)), scrubbed, "{message}");
        }
    }

    #[test]
    fn node_names_under_home_or_a_drive_become_file_names() {
        let home = Path::new("/Users/someone");
        assert_eq!(node_name("/Users/someone/scene/Hero", Some(home)), "Hero");
        assert_eq!(node_name("C:\\work\\Hero.fbx", Some(home)), "Hero.fbx");
        assert_eq!(node_name("~/x/Hero", None), "Hero");
        assert_eq!(node_name("~\\x\\Hero", None), "Hero");
        assert_eq!(node_name("/World/Hero", Some(home)), "/World/Hero");
        assert_eq!(
            node_name("/Users/someoneelse/Hero", Some(home)),
            "/Users/someoneelse/Hero"
        );
        assert_eq!(node_name("Hero_mesh", Some(home)), "Hero_mesh");
    }
}
