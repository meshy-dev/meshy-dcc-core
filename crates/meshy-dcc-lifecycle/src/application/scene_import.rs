//! Shared scene-import helpers used by both the CLI (including `client-only`
//! and `--no-default-features --features gateway` builds) and the gateway's
//! import service:
//!
//! - Path/URL/secret scrubbing for import read-back messages and node names
//! - `ImportOutcome` and `parse_import_result` for connector `ImportToSceneResult`
//! - Connector catalog facts and install commands (`ConnectorCatalog`)
//! - Shared gateway import job timeout budgets

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use meshy_dcc_catalog::CatalogEntry;
use meshy_dcc_models::import_params::{FileContents, PrivateValue};
use serde_json::{Value, json};

use crate::application::instance_launch::plan::normalized_dcc_key;

/// Most node names, and most animation names, a read-back lists.
const MAX_READBACK_NODES: usize = 100;

/// Policies a `needs_action` may offer besides `cancel`.
const RESOLUTION_POLICIES: &[&str] = &["close_and_new", "import_resource"];

/// How long starting a host and waiting for it to be ready may take.
pub const LAUNCH_START_TIMEOUT: Duration = Duration::from_secs(90);

/// How long a started host may take to connect and declare its import.
pub const LAUNCH_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(90);

/// What to do when a live instance has not published `scene_import`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingDeclaration {
    Wait,
    Retry,
    Upgrade,
}

/// First published adapter releases that declare scene import (including
/// an explicit `false`). A declaration always takes precedence over version.
const FIRST_DECLARATION: &[(&str, &str)] = &[
    ("3dsmax", "0.1.5"),
    ("blender", "0.1.5"),
    ("freecad", "0.1.4"),
    ("godot", "0.1.5"),
    ("houdini", "0.1.5"),
    ("material_maker", "0.1.4"),
    ("maya", "0.1.5"),
    ("openscad", "0.1.4"),
    ("openusd", "0.1.3"),
    ("roblox", "0.1.5"),
    ("sketchup", "0.1.1"),
    ("substance3d_painter", "0.1.4"),
    ("touchdesigner", "0.1.1"),
    ("unity", "0.1.4"),
    ("unreal", "0.1.5"),
    ("zbrush", "0.1.5"),
];

/// Versions can rule out a declaration, never authorize an import. For
/// unversioned registry rows retain the two-heartbeat compatibility window.
#[must_use]
pub fn missing_declaration(
    dcc: &str,
    adapter_version: Option<&str>,
    source: Option<&str>,
    registered_at: Option<SystemTime>,
    now: SystemTime,
) -> MissingDeclaration {
    // Only the file registry carries capability updates. HTTP and relay
    // carry fingerprints, and mDNS advertises the server version. A local
    // registry read omits the source.
    let adapter_version = adapter_version.filter(|_| matches!(source, None | Some("file")));
    let name = normalized_dcc_key(meshy_dcc_models::DccName::parse(dcc).as_str());
    if let Some(raw) = adapter_version
        && let Ok(version) = semver::Version::parse(raw.trim().trim_start_matches('v'))
        && let Some((_, first)) = FIRST_DECLARATION.iter().find(|(key, _)| *key == name)
        && version < semver::Version::parse(first).expect("valid release version")
    {
        return MissingDeclaration::Upgrade;
    }
    if registered_at
        .is_some_and(|at| meshy_dcc_models::import_params::in_declaration_grace(at, now))
    {
        MissingDeclaration::Wait
    } else if adapter_version.is_some() {
        MissingDeclaration::Retry
    } else {
        MissingDeclaration::Upgrade
    }
}

/// How long redeeming the ticket and downloading the asset may take
/// together, retries included. Meshy preparing the file does not count.
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// An import with at most one animation, including loading its skill.
pub const IMPORT_CALL_BUDGET: Duration = Duration::from_secs(120);
/// Upper bound for a single import, even with a long animation list.
pub const MAX_IMPORT_CALL_BUDGET: Duration = Duration::from_secs(600);

/// Some connectors import each animation separately. A URL or local file
/// has no list to count, so allow five minutes for a potentially animated
/// file without parsing it a second time outside the connector.
#[must_use]
pub fn import_call_budget(
    contents: &FileContents,
    accepts_animation: bool,
    format: &str,
) -> Duration {
    if !accepts_animation
        || contents.animation == Some(false)
        || matches!(format, "obj" | "stl" | "ply")
    {
        return IMPORT_CALL_BUDGET;
    }
    let Some(names) = &contents.animation_names else {
        return Duration::from_secs(300);
    };
    let extra = u32::try_from(names.0.len().saturating_sub(1)).unwrap_or(u32::MAX);
    (IMPORT_CALL_BUDGET + Duration::from_secs(15) * extra).min(MAX_IMPORT_CALL_BUDGET)
}

/// How long Meshy may prepare a ticket's file, from its first `preparing`
/// answer, in all: waits for an account do not count.
pub const PREPARE_TIMEOUT: Duration = Duration::from_secs(600);

/// How long a job waits for a usable Meshy account in all.
pub const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(600);

/// The longest a job runs apart from Meshy preparing its file
/// ([`PREPARE_LIMIT`]), waiting for a Meshy account ([`ACCOUNT_WAIT_LIMIT`])
/// and a decision it waits for: starting the host and waiting for its
/// declaration, redeeming and downloading with retries (also across waits for
/// an account), and the import call. A client that waits for a job at least
/// this long never gives up on a job the gateway still runs.
pub const JOB_LIMIT_WITHOUT_PREPARING: Duration = LAUNCH_START_TIMEOUT
    .saturating_add(LAUNCH_REGISTRATION_TIMEOUT)
    .saturating_add(DOWNLOAD_TIMEOUT)
    .saturating_add(MAX_IMPORT_CALL_BUDGET);

/// How long Meshy may prepare a ticket's file, from its first `preparing`
/// answer, in all.
pub const PREPARE_LIMIT: Duration = PREPARE_TIMEOUT;

/// How long a job may wait for a usable Meshy account, in all.
pub const ACCOUNT_WAIT_LIMIT: Duration = ACCOUNT_TIMEOUT;

// ── scrubbing ────────────────────────────────────────────────────────────────

/// `message` with every URL replaced by `<url>`, every absolute path by
/// `<path>`, and every import ticket, API key, bearer token or JWT by
/// `<redacted>`. Whitespace and surrounding punctuation are kept.
#[must_use]
pub fn scrub_message(message: &str) -> String {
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

    fn is_blank(&self) -> bool {
        self.lead.is_empty() && self.core.is_empty() && self.trail.is_empty()
    }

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

    fn may_cross(&self) -> bool {
        self.lead.is_empty()
            && self.trail.is_empty()
            && !self.core.contains("://")
            && self.path_start().is_none()
    }

    fn may_join(&self) -> bool {
        self.lead.is_empty() && !self.core.contains("://") && self.path_start().is_none()
    }
}

const QUOTES: &[char] = &['"', '\'', '`'];
const QUOTED_WORDS: usize = 16;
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

fn has_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && (1..=5).contains(&ext.len())
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
            && ext.chars().any(|c| c.is_ascii_alphabetic())
    })
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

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
                let lead = gap + usize::from(after[gap..].starts_with(['"', '\'']));
                let credential = &after[lead..];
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
#[must_use]
pub fn node_name(name: &str, home: Option<&Path>) -> String {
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

// ── outcome parsing ──────────────────────────────────────────────────────────

/// Normalized outcome of one import tool call.
#[derive(Debug, Clone)]
pub enum ImportOutcome {
    Ok {
        readback: PrivateValue,
        message: Option<String>,
    },
    NeedsAction {
        code: String,
        message: String,
        details: Value,
    },
    Error {
        code: String,
        message: String,
    },
}

impl ImportOutcome {
    pub fn error(code: &str, message: impl Into<String>) -> Self {
        Self::Error {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

/// Judge a connector's answer: `ImportToSceneResult`, directly
/// or in a `context` or `data` envelope, possibly inside MCP content or the
/// `output` of a REST call answer (`{slug, output, request_id}`).
pub fn parse_import_result(raw: &Value, supports_project_options: bool) -> ImportOutcome {
    let raw = call_output(raw);
    let payload = unwrap_tool_payload(raw);
    let result = result_of(&payload);
    let flagged_error = raw.get("isError").and_then(Value::as_bool) == Some(true);
    let success = result
        .get("success")
        .or_else(|| payload.get("success"))
        .and_then(Value::as_bool);

    // A main-thread deadline can arrive inside an otherwise successful
    // MCP response. The host may still be reading the staged file.
    if flagged_error {
        match payload["code"].as_str() {
            Some("OUTCOME_UNKNOWN") => {
                return ImportOutcome::error(
                    "outcome_unknown",
                    "The connector did not answer in time.",
                );
            }
            Some("NOT_APPLIED") => {
                return ImportOutcome::error(
                    "instance_offline",
                    "The import expired before the host could start it.",
                );
            }
            _ => {}
        }
    }

    if success == Some(true) && !flagged_error {
        let nodes: Vec<&str> = result
            .get("imported_nodes")
            .and_then(Value::as_array)
            .map(|nodes| nodes.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if nodes.is_empty() {
            return ImportOutcome::error(
                "readback_empty",
                "the connector reported success but read back no imported objects",
            );
        }
        let home = dirs::home_dir();
        let listed: Vec<String> = nodes
            .iter()
            .take(MAX_READBACK_NODES)
            .map(|name| node_name(name, home.as_deref()))
            .collect();
        let warnings: Vec<Value> = result
            .get("warnings")
            .and_then(Value::as_array)
            .map(|warnings| {
                warnings
                    .iter()
                    .filter_map(|warning| {
                        let code = warning.get("code")?.as_str()?;
                        let message = warning.get("message").and_then(Value::as_str).unwrap_or("");
                        Some(json!({"code": code, "message": scrub_message(message)}))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut readback = json!({
            "imported_nodes": listed,
            "imported_count": nodes.len(),
            "warnings": warnings,
        });
        read_animations(result, home.as_deref(), &mut readback);
        return ImportOutcome::Ok {
            readback: readback.into(),
            message,
        };
    }

    if let Some(needs_action) = result
        .pointer("/extra/needs_action")
        .filter(|value| value.is_object())
        && supports_project_options
    {
        return needs_action_outcome(needs_action, result);
    }

    let message = result
        .get("error_message")
        .or_else(|| payload.get("error"))
        .or_else(|| payload.get("message"))
        .and_then(Value::as_str)
        .filter(|message| !message.trim().is_empty())
        .unwrap_or(if success.is_none() && !flagged_error {
            "the connector returned no import result"
        } else {
            "the connector reported that the import failed"
        });
    ImportOutcome::error("import_failed", message)
}

/// Copy what the connector's `extra` says of the imported animations into
/// `readback`; what it does not say is left out.
fn read_animations(result: &Value, home: Option<&Path>, readback: &mut Value) {
    let Some(extra) = result.get("extra") else {
        return;
    };
    if let Some(names) = extra.get("imported_animations").and_then(Value::as_array) {
        readback["imported_animations"] = names
            .iter()
            .filter_map(Value::as_str)
            .take(MAX_READBACK_NODES)
            .map(|name| node_name(name, home))
            .collect();
    }
    for key in ["imported_animation_count", "expected_animation_count"] {
        if let Some(count) = extra.get(key).and_then(Value::as_u64) {
            readback[key] = count.into();
        }
    }
}

/// Why a connector did not import, in its own terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorError {
    /// Its code, such as `unsupported_format`.
    pub code: String,
    /// The sentence it sent along.
    pub message: Option<String>,
}

/// The connector's own error in the answer [`parse_import_result`] judges.
/// `None` when its `error` is missing, or not a code but a sentence or an
/// exception's name.
#[must_use]
pub fn connector_error(raw: &Value) -> Option<ConnectorError> {
    let payload = unwrap_tool_payload(call_output(raw));
    let text = |key: &str| {
        [&payload, result_of(&payload)]
            .into_iter()
            .find_map(|value| value.get(key)?.as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let code = text("error").filter(|code| {
        code.len() <= 48
            && code.starts_with(|c: char| c.is_ascii_lowercase())
            && code
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })?;
    Some(ConnectorError {
        code: code.to_string(),
        message: text("message").map(str::to_string),
    })
}

/// The tool's answer in a REST call answer, else `raw`.
fn call_output(raw: &Value) -> &Value {
    raw.get("output")
        .filter(|_| raw.get("slug").is_some())
        .unwrap_or(raw)
}

/// The `ImportToSceneResult` in a connector's answer.
fn result_of(payload: &Value) -> &Value {
    ["context", "data"]
        .iter()
        .filter_map(|key| payload.get(*key))
        .find(|inner| inner.get("success").is_some() || inner.get("imported_nodes").is_some())
        .unwrap_or(payload)
}

fn needs_action_outcome(needs_action: &Value, result: &Value) -> ImportOutcome {
    let code = needs_action
        .get("code")
        .and_then(Value::as_str)
        .filter(|code| {
            !code.is_empty()
                && code.len() <= 64
                && code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
        .unwrap_or("needs_action")
        .to_string();
    let message = needs_action
        .get("message")
        .or_else(|| result.get("error_message"))
        .and_then(Value::as_str)
        .unwrap_or("The host needs a decision before it imports")
        .to_string();
    let details = needs_action.get("details").unwrap_or(&Value::Null);
    let dirty = details
        .get("dirty")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let file_name = details
        .get("file_name")
        .and_then(Value::as_str)
        .and_then(|name| name.rsplit(['/', '\\']).find(|part| !part.is_empty()))
        .map(|name| Value::String(name.to_string()))
        .unwrap_or(Value::Null);
    let mut allowed: Vec<&str> = Vec::new();
    for policy in details
        .get("allowed_policies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let offered = RESOLUTION_POLICIES.contains(&policy)
            && !(dirty && policy == "close_and_new")
            && !allowed.contains(&policy);
        if offered {
            allowed.push(policy);
        }
    }
    ImportOutcome::NeedsAction {
        code,
        message,
        details: json!({
            "dirty": dirty,
            "file_name": file_name,
            "allowed_policies": allowed,
        }),
    }
}

fn unwrap_tool_payload(raw: &Value) -> Value {
    if let Some(structured) = raw.get("structuredContent").filter(|v| v.is_object()) {
        return structured.clone();
    }
    if let Some(items) = raw.get("content").and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str)
                && let Ok(parsed) = serde_json::from_str::<Value>(text)
                && parsed.is_object()
            {
                return parsed;
            }
        }
    }
    raw.clone()
}

// ── catalog install commands ─────────────────────────────────────────────────

pub const BUNDLED_CATALOG: &str = include_str!("../../../../meshy-dcc-catalog.yml");

/// Catalog facts about one DCC's connector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogHost {
    /// The connector installs into a project (`project_steps`).
    pub per_project: bool,
    /// A build is published for this system.
    pub available_here: bool,
}

/// The bundled catalog's entries, parsed once.
pub fn bundled_entries() -> &'static [CatalogEntry] {
    static ENTRIES: OnceLock<Vec<CatalogEntry>> = OnceLock::new();
    ENTRIES.get_or_init(|| meshy_dcc_catalog::load_from_str(BUNDLED_CATALOG).unwrap_or_default())
}

/// One catalog's entries, and what they say about each connector on this
/// system.
#[derive(Debug)]
pub struct ConnectorCatalog {
    entries: Vec<CatalogEntry>,
    hosts: BTreeMap<String, CatalogHost>,
}

impl ConnectorCatalog {
    #[must_use]
    pub fn new(entries: Vec<CatalogEntry>) -> Self {
        let platform =
            meshy_dcc_updater::meshy_release::current_platform().unwrap_or("unsupported");
        let hosts = catalog_hosts(&entries, platform);
        Self { entries, hosts }
    }

    /// The catalog compiled into this binary.
    pub fn bundled() -> Arc<Self> {
        static BUNDLED: OnceLock<Arc<ConnectorCatalog>> = OnceLock::new();
        BUNDLED
            .get_or_init(|| Arc::new(Self::new(bundled_entries().to_vec())))
            .clone()
    }

    #[must_use]
    pub fn entries(&self) -> &[CatalogEntry] {
        &self.entries
    }

    /// The connectors, keyed by DCC type as entries spell it, trimmed and in
    /// lower case.
    #[must_use]
    pub fn hosts(&self) -> &BTreeMap<String, CatalogHost> {
        &self.hosts
    }

    /// The connector of `dcc_type`, however it is spelled.
    #[must_use]
    pub fn host(&self, dcc_type: &str) -> Option<CatalogHost> {
        let key = normalized_dcc_key(dcc_type);
        self.hosts
            .iter()
            .find(|(dcc, _)| normalized_dcc_key(dcc) == key)
            .map(|(_, host)| *host)
    }

    /// The command that installs or upgrades the `dcc_type` connector, with
    /// `--project <project-folder>` when this catalog lists it as a
    /// per-project connector.
    #[must_use]
    pub fn install_command(&self, dcc_type: &str) -> String {
        install_command(
            dcc_type,
            self.host(dcc_type).is_some_and(|host| host.per_project),
        )
    }
}

/// Connector facts of `entries` on `platform` (`macos-arm64`, ...).
pub fn catalog_hosts(entries: &[CatalogEntry], platform: &str) -> BTreeMap<String, CatalogHost> {
    let mut hosts = BTreeMap::new();
    for entry in entries {
        if !entry.tags.iter().any(|t| t.eq_ignore_ascii_case("adapter")) {
            continue;
        }
        let Some(install) = entry.install.as_ref() else {
            continue;
        };
        let per_project = install
            .host
            .iter()
            .chain(install.platforms.values().filter_map(|p| p.host.as_ref()))
            .any(|host| !host.project_steps.is_empty());
        let published = entry
            .policy
            .as_ref()
            .is_none_or(|policy| policy.installation != "not_available");
        let built_here = install.platforms.is_empty() || install.platforms.contains_key(platform);
        for dcc in &entry.dcc {
            let dcc = dcc.trim().to_ascii_lowercase();
            if dcc.is_empty() {
                continue;
            }
            hosts.insert(
                dcc,
                CatalogHost {
                    per_project,
                    available_here: published && built_here,
                },
            );
        }
    }
    hosts
}

/// The command a user runs to install or upgrade the `dcc_type` connector.
/// A per-project connector's command carries the literal `<project-folder>`.
#[must_use]
pub fn install_command(dcc_type: &str, per_project: bool) -> String {
    if per_project {
        format!("meshy-dcc install --dcc-type {dcc_type} --project <project-folder> --execute")
    } else {
        format!("meshy-dcc install --dcc-type {dcc_type} --execute")
    }
}

/// [`ConnectorCatalog::install_command`] of the catalog in effect.
#[must_use]
pub fn connector_install_command(dcc_type: &str) -> String {
    ConnectorCatalog::current().install_command(dcc_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_declarations_use_the_connectors_own_release_history() {
        let now = SystemTime::now();
        let old = now - Duration::from_secs(20);
        for (dcc, version) in [
            ("3ds Max", "0.1.7"),
            ("maya", "0.1.5"),
            ("unity", "0.1.4"),
            ("substance3d-painter", "0.1.4"),
        ] {
            assert_eq!(
                missing_declaration(dcc, Some(version), None, Some(now), now),
                MissingDeclaration::Wait
            );
            assert_eq!(
                missing_declaration(dcc, Some(version), Some("file"), Some(old), now),
                MissingDeclaration::Retry
            );
        }
        assert_eq!(
            missing_declaration("maya", Some("0.1.4"), None, Some(now), now),
            MissingDeclaration::Upgrade
        );
    }

    #[test]
    fn import_time_grows_with_the_animation_list_and_stops_at_ten_minutes() {
        use meshy_dcc_models::import_params::AnimationNames;

        for (count, seconds) in [
            (0, 120),
            (1, 120),
            (2, 135),
            (8, 225),
            (30, 555),
            (33, 600),
            (100, 600),
        ] {
            let contents = FileContents {
                animation_names: Some(AnimationNames(vec![String::new(); count])),
                ..FileContents::default()
            };
            assert_eq!(
                import_call_budget(&contents, true, "fbx").as_secs(),
                seconds
            );
        }
        let mut unknown = FileContents::default();
        assert_eq!(import_call_budget(&unknown, true, "fbx").as_secs(), 300);
        assert_eq!(import_call_budget(&unknown, false, "fbx").as_secs(), 120);
        assert_eq!(import_call_budget(&unknown, true, "obj").as_secs(), 120);
        unknown.animation = Some(false);
        assert_eq!(import_call_budget(&unknown, true, "fbx").as_secs(), 120);
    }

    #[test]
    fn scrub_and_node_name_preserve_contract() {
        assert_eq!(
            scrub_message("Texture /tmp/x/a.png was not found."),
            "Texture <path> was not found."
        );
        assert_eq!(
            scrub_message("key msy_AbCdEf0123456789xyz is invalid"),
            "key <redacted> is invalid"
        );
        assert_eq!(node_name("C:\\work\\Hero.fbx", None), "Hero.fbx");
        assert_eq!(node_name("/World/Hero", None), "/World/Hero");
    }

    #[test]
    fn install_command_handles_per_project_hosts() {
        let catalog = ConnectorCatalog::bundled();
        assert_eq!(
            catalog.install_command("blender"),
            "meshy-dcc install --dcc-type blender --execute"
        );
        assert_eq!(
            catalog.install_command("unity"),
            "meshy-dcc install --dcc-type unity --project <project-folder> --execute"
        );
    }

    #[test]
    fn a_connector_error_is_read_only_when_it_is_a_code() {
        let read = |error: Value| {
            let answer = json!({"success": false, "error": error, "message": "No."});
            let in_mcp = json!({"structuredContent": answer, "isError": true});
            let in_call = json!({"slug": "a__b", "output": in_mcp});
            assert_eq!(connector_error(&answer), connector_error(&in_call));
            connector_error(&answer)
        };
        let error = read(json!("unsupported_format")).unwrap();
        assert_eq!(error.code, "unsupported_format");
        assert_eq!(error.message.as_deref(), Some("No."));
        for other in [
            json!("RuntimeError"),
            json!("The file /tmp/a.glb is broken"),
            json!(""),
            json!({"kind": "backend"}),
            Value::Null,
        ] {
            assert_eq!(read(other.clone()), None, "{other}");
        }
        let nested = json!({"success": false, "context": {"success": false, "error": "bad_file"}});
        assert_eq!(connector_error(&nested).unwrap().code, "bad_file");
    }

    #[test]
    fn parse_import_result_handles_ok_and_error() {
        let ok = parse_import_result(&json!({"success": true, "imported_nodes": ["Cube"]}), false);
        assert!(matches!(ok, ImportOutcome::Ok { .. }));
        let err = parse_import_result(&json!({"success": true, "imported_nodes": []}), false);
        assert!(matches!(err, ImportOutcome::Error { code, .. } if code == "readback_empty"));
    }
}
