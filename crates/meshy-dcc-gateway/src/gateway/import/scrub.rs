//! Keep local paths and URLs out of what the import routes return.

use std::path::Path;

/// `message` with every URL replaced by `<url>` and every absolute path by
/// `<path>`. Whitespace and surrounding punctuation are kept.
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

    /// Whether this word goes on with a path that a space interrupted.
    fn continues_path(&self) -> bool {
        self.lead.is_empty()
            && !self.core.contains("://")
            && !looks_like_path(self.core)
            && self.core.contains(['/', '\\'])
    }
}

fn scrub_with_home(message: &str, home: Option<&Path>) -> String {
    let message = replace_home(message, home);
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
        } else if looks_like_path(word.core) {
            out.push_str("<path>");
            // A path with spaces in it goes on through the words that
            // continue it, until closing punctuation ends it.
            while words[last].trail.is_empty()
                && words.get(last + 1).is_some_and(Word::continues_path)
            {
                last += 1;
            }
        } else {
            out.push_str(word.core);
        }
        out.push_str(words[last].trail);
        out.push_str(words[last].space);
        i = last + 1;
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
        || word.contains("=/")
}

/// An imported node name as the routes return it: a name under the user's
/// home directory, `~`, a drive letter or a network share becomes its last
/// component. Other names (including scene paths like `/World/Hero`) stay.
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
    if drive || under_home || name.starts_with("~/") || name.starts_with("\\\\") {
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
    fn node_names_under_home_or_a_drive_become_file_names() {
        let home = Path::new("/Users/someone");
        assert_eq!(node_name("/Users/someone/scene/Hero", Some(home)), "Hero");
        assert_eq!(node_name("C:\\work\\Hero.fbx", Some(home)), "Hero.fbx");
        assert_eq!(node_name("~/x/Hero", None), "Hero");
        assert_eq!(node_name("/World/Hero", Some(home)), "/World/Hero");
        assert_eq!(
            node_name("/Users/someoneelse/Hero", Some(home)),
            "/Users/someoneelse/Hero"
        );
        assert_eq!(node_name("Hero_mesh", Some(home)), "Hero_mesh");
    }
}
