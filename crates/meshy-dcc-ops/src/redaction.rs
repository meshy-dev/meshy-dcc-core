//! Public-safe redaction helpers shared by bug reports and feedback bundles.

use serde_json::{Map, Value};

/// Project a `doctor` snapshot into its public-safe form: redact auth fields,
/// filesystem paths, URLs, network endpoints, and private identifiers.
#[must_use]
pub fn project_public_doctor(value: &Value) -> Value {
    sanitize_json(value, None)
}

/// Recursively sanitize a JSON value, redacting sensitive, path, URL,
/// endpoint, and identifier keys as well as inline values.
#[must_use]
pub fn sanitize_json(value: &Value, key: Option<&str>) -> Value {
    if let Some(key) = key {
        if sensitive_key(key) {
            return Value::String("[auth-redacted]".to_string());
        }
        if path_key(key) {
            return Value::String("[path-redacted]".to_string());
        }
        if url_key(key) {
            return Value::String("[url-redacted]".to_string());
        }
        if endpoint_key(key) {
            return Value::String("[endpoint-redacted]".to_string());
        }
        if identifier_key(key) {
            return Value::String("[id-redacted]".to_string());
        }
    }
    match value {
        Value::String(text) => Value::String(sanitize_public_text(text)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| sanitize_json(item, key)).collect())
        }
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(child_key, child)| {
                    (child_key.clone(), sanitize_json(child, Some(child_key)))
                })
                .collect::<Map<String, Value>>(),
        ),
        scalar => scalar.clone(),
    }
}

/// Whether `key` names an authentication or secret field.
#[must_use]
pub fn sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase().replace('-', "_");
    [
        "token",
        "secret",
        "password",
        "credential",
        "authorization",
        "api_key",
        "access_key",
        "private_key",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn path_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("path") || lower.ends_with("_dir") || lower == "directory"
}

fn url_key(key: &str) -> bool {
    key.to_ascii_lowercase().contains("url")
}

fn endpoint_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "host" | "hostname" | "port" | "addr" | "address" | "bind" | "endpoint"
    )
}

fn identifier_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower == "pid"
        || lower.ends_with("_pid")
        || lower.ends_with("_id")
        || lower == "instance_short"
        || lower == "display_name"
}

/// Redact a short value if it contains an absolute path, URI scheme, or credential marker.
#[must_use]
pub fn sanitize_public_text(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if contains_absolute_path(text) {
        return "[path-redacted]".to_string();
    }
    if contains_uri_scheme(text) {
        return "[url-redacted]".to_string();
    }
    if ["token=", "secret=", "password=", "bearer ", "api_key="]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return "[auth-redacted]".to_string();
    }
    text.to_string()
}

/// Like [`sanitize_public_text`] for prose: only the paths and URLs in it are
/// replaced, so the rest of the sentence stays readable. Text that mentions a
/// credential is still replaced whole.
#[must_use]
pub fn sanitize_public_prose(text: &str) -> String {
    if sanitize_public_text(text) == "[auth-redacted]" {
        return "[auth-redacted]".to_string();
    }
    let mut out = String::with_capacity(text.len());
    for piece in text.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end_matches(char::is_whitespace);
        let space = &piece[word.len()..];
        // URL first: `http://` would otherwise read as a drive path.
        if contains_uri_scheme(word) {
            out.push_str("[url]");
        } else if contains_absolute_path(word) {
            out.push_str("[path]");
        } else {
            out.push_str(word);
        }
        out.push_str(space);
    }
    out
}

fn contains_uri_scheme(text: &str) -> bool {
    let bytes = text.as_bytes();
    (0..bytes.len()).any(|start| {
        if !bytes[start].is_ascii_alphabetic()
            || (start > 0 && uri_scheme_character(bytes[start - 1]))
        {
            return false;
        }
        let mut end = start + 1;
        while end < bytes.len() && uri_scheme_character(bytes[end]) {
            end += 1;
        }
        bytes.get(end) == Some(&b':')
            && bytes
                .get(end + 1)
                .is_some_and(|character| !character.is_ascii_whitespace())
    })
}

fn uri_scheme_character(character: u8) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, b'+' | b'-' | b'.')
}

/// Whether `text` contains a Windows drive path, UNC share, or Unix absolute path.
#[must_use]
pub fn contains_absolute_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.windows(3).any(|window| {
        window[0].is_ascii_alphabetic()
            && window[1] == b':'
            && (window[2] == b'\\' || window[2] == b'/')
    }) || ["\\\\", "/Users/", "/home/", "/mnt/", "/studio/"]
        .iter()
        .any(|prefix| text.contains(prefix))
        || text
            .split(|character: char| {
                character.is_whitespace() || "\"'`()[]<>=,;".contains(character)
            })
            .any(is_unix_path)
}

/// A multi-segment path from the filesystem root, such as `/var/folders/ab/x.pid`.
fn is_unix_path(token: &str) -> bool {
    token.strip_prefix('/').is_some_and(|rest| {
        rest.starts_with(|character: char| {
            character.is_alphanumeric() || "._~-$%".contains(character)
        }) && rest.contains('/')
    })
}
