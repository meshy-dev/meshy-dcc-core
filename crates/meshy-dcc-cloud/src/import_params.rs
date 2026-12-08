//! The rules for import parameters (DCC type, format, name, frame rate,
//! conflict policy and request or task IDs).
//!
//! The gateway's import routes, its pending-import queue and the CLI's
//! `meshy-dcc://import` link parser check the same parameters; each keeps its
//! own error codes and messages and applies the rules from here.

use serde::{Deserialize, Serialize};

/// Longest accepted DCC type identifier.
pub const MAX_IDENTIFIER_LEN: usize = 64;

/// Longest accepted asset format (file extension).
pub const MAX_FORMAT_LEN: usize = 16;

/// Longest accepted display name, request ID or task ID.
pub const MAX_TEXT_LEN: usize = 128;

/// Highest accepted frame rate.
pub const MAX_FRAME_RATE: f64 = 240.0;

/// What a host does when a project is already open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    Ask,
    CloseAndNew,
    ImportResource,
}

/// Every accepted conflict policy, in its wire spelling.
pub const ALLOWED_CONFLICT_POLICIES: &[&str] = &["ask", "close_and_new", "import_resource"];

impl ConflictPolicy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::CloseAndNew => "close_and_new",
            Self::ImportResource => "import_resource",
        }
    }

    /// Parse a policy, ignoring case and surrounding whitespace.
    #[must_use]
    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "close_and_new" => Some(Self::CloseAndNew),
            "import_resource" => Some(Self::ImportResource),
            _ => None,
        }
    }
}

/// A letter or digit, then letters, digits, `_` or `-`, at most `max_len` bytes.
#[must_use]
pub fn is_identifier(value: &str, max_len: usize) -> bool {
    value.len() <= max_len
        && value
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Letters, digits, `_` or `-` only, at most `max_len` bytes; may be empty.
#[must_use]
pub fn is_slug_chars(value: &str, max_len: usize) -> bool {
    value.len() <= max_len
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A non-empty alphanumeric file extension of at most [`MAX_FORMAT_LEN`] bytes.
#[must_use]
pub fn is_format(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_FORMAT_LEN
        && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// At most [`MAX_TEXT_LEN`] bytes and no control characters.
#[must_use]
pub fn is_printable_text(value: &str) -> bool {
    value.len() <= MAX_TEXT_LEN && !value.chars().any(char::is_control)
}

/// A finite frame rate in `(0, MAX_FRAME_RATE]`.
#[must_use]
pub fn is_frame_rate(value: f64) -> bool {
    value.is_finite() && value > 0.0 && value <= MAX_FRAME_RATE
}

/// A display name that cannot be read as a path: at most [`MAX_TEXT_LEN`]
/// bytes, without `/`, `\`, `..` or NUL. Expects the trimmed name.
#[must_use]
pub fn is_safe_name(value: &str) -> bool {
    value.len() <= MAX_TEXT_LEN
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains("..")
        && !value.contains('\0')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_start_with_a_letter_or_digit() {
        assert!(is_identifier("blender", MAX_IDENTIFIER_LEN));
        assert!(is_identifier("substance3d-painter", MAX_IDENTIFIER_LEN));
        assert!(is_identifier("3ds_max", MAX_IDENTIFIER_LEN));
        for bad in ["", "-blender", "_x", "Bad Type!", "a/b", &"a".repeat(65)] {
            assert!(!is_identifier(bad, MAX_IDENTIFIER_LEN), "{bad}");
        }
        assert!(is_slug_chars("-x_", 64));
        assert!(is_slug_chars("", 64));
        assert!(!is_slug_chars("a b", 64));
    }

    #[test]
    fn formats_names_text_and_frame_rates() {
        assert!(is_format("glb"));
        for bad in ["", "g.lb", "a b", &"a".repeat(17)] {
            assert!(!is_format(bad), "{bad}");
        }
        assert!(is_safe_name("Hero Model"));
        for bad in ["../x", "a/b", "a\\b", "a\0b", &"n".repeat(129)] {
            assert!(!is_safe_name(bad), "{bad:?}");
        }
        assert!(is_printable_text("req-1"));
        assert!(!is_printable_text("a\nb"));
        assert!(!is_printable_text(&"r".repeat(129)));
        assert!(is_frame_rate(30.0));
        assert!(is_frame_rate(240.0));
        for bad in [0.0, -1.0, 240.5, f64::NAN, f64::INFINITY] {
            assert!(!is_frame_rate(bad), "{bad}");
        }
    }

    #[test]
    fn conflict_policies_round_trip() {
        for raw in ALLOWED_CONFLICT_POLICIES {
            let policy = ConflictPolicy::parse_str(raw).unwrap();
            assert_eq!(policy.as_str(), *raw);
        }
        assert_eq!(
            ConflictPolicy::parse_str(" Close_And_New "),
            Some(ConflictPolicy::CloseAndNew)
        );
        assert_eq!(ConflictPolicy::parse_str("maybe"), None);
    }
}
