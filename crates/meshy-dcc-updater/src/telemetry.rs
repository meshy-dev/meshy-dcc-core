//! Client-side anonymous usage telemetry switches, install ID, local counter
//! log, and persisted rollup state (see `docs/telemetry.md`).
//!
//! The CLI appends lines to `counters.log` and manages opt-in/opt-out state
//! here without linking the gateway or rollup sender. The gateway builds and
//! posts daily aggregate rollups from the same files.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Meshy's Statsig client SDK key, the one its web app ships to browsers.
/// Public by design; a server secret never goes here.
pub const STATSIG_CLIENT_KEY: &str = "client-R6Mroa01eoB5HcNS9bbwH6WGALoYn1ZVTS0Jn3WkELw";
pub const STATSIG_HOST: &str = "https://events.statsigapi.net";
/// Test-only: override the host of the daily request.
pub const HOST_ENV: &str = "MESHY_DCC_TELEMETRY_HOST";
/// Test-only: seconds the gateway waits after start before its first rollup.
pub const DELAY_ENV: &str = "MESHY_DCC_TELEMETRY_DELAY_SECS";
/// `0` turns telemetry off; `1` turns it on in a debug build.
pub const ENV: &str = "MESHY_DCC_TELEMETRY";
pub const SETTING: &str = "telemetry";
pub const DOCS_URL: &str = "https://docs.meshy.ai/en/webapp/plugins/meshy-dcc/telemetry";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const NOTICE: &str = "Meshy DCC Core reports its first start and sends anonymous, aggregate usage counts daily \
(versions, OS, connector types, installation and import outcomes, tool-call counts by skill and outcome) to Meshy's analytics service. \
It never sends tool arguments, file paths, scene or project names, or prompts. \
Turn it off with `meshy-dcc telemetry off` or DO_NOT_TRACK=1. Details:";

// ── consent ──────────────────────────────────────────────────────────────────

pub const CI_VARS: &[&str] = &[
    "CI",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "BUILDKITE",
    "CIRCLECI",
    "TRAVIS",
    "JENKINS_URL",
    "TEAMCITY_VERSION",
    "TF_BUILD",
    "BITBUCKET_BUILD_NUMBER",
    "CODEBUILD_BUILD_ID",
    "DRONE",
];

fn truthy(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

/// Why telemetry is off, given an environment lookup and the saved setting;
/// `None` when it is on.
pub fn disabled_reason_from(
    env: impl Fn(&str) -> Option<String>,
    setting: bool,
    debug_build: bool,
) -> Option<&'static str> {
    if env("DO_NOT_TRACK").is_some_and(|v| truthy(&v)) {
        return Some("DO_NOT_TRACK");
    }
    let explicit = env(ENV);
    if explicit.as_deref().is_some_and(|v| !truthy(v)) {
        return Some(ENV);
    }
    if CI_VARS
        .iter()
        .any(|var| env(var).is_some_and(|v| truthy(&v)))
    {
        return Some("ci");
    }
    if !setting {
        return Some("setting");
    }
    // Development builds (and every `cargo test`) stay quiet unless asked.
    if debug_build && !explicit.as_deref().is_some_and(truthy) {
        return Some("debug_build");
    }
    None
}

pub fn disabled_reason() -> Option<&'static str> {
    disabled_reason_from(
        |key| std::env::var(key).ok(),
        crate::settings::get_bool(SETTING, true),
        cfg!(debug_assertions),
    )
}

pub fn enabled() -> bool {
    disabled_reason().is_none()
}

pub fn destination_url() -> String {
    let host = std::env::var(HOST_ENV)
        .ok()
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| STATSIG_HOST.to_string());
    format!("{}/v1/log_event", host.trim_end_matches('/'))
}

/// Bumped whenever telemetry is disabled or reset in-process so any in-flight
/// `send()` that passed `can_send_async` before opt-out aborts before `post()`.
static OPT_OUT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[doc(hidden)]
pub fn opt_out_generation() -> u64 {
    OPT_OUT_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

#[doc(hidden)]
pub fn note_opt_out() {
    OPT_OUT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Turn telemetry on or off. Off also drops anything not yet sent.
pub fn set_enabled(on: bool) -> anyhow::Result<()> {
    if !on {
        note_opt_out();
    }
    crate::settings::set_bool(SETTING, on)?;
    if !on {
        let _ = std::fs::remove_file(dir().join(COUNTERS));
        let _ = std::fs::remove_file(dir().join(SENDING));
        let mut state = State::load();
        state.queues.statsig.clear();
        state.save();
    }
    Ok(())
}

// ── files ────────────────────────────────────────────────────────────────────

#[doc(hidden)]
pub const INSTALL_ID: &str = "install_id";
#[doc(hidden)]
pub const COUNTERS: &str = "counters.log";
#[doc(hidden)]
pub const SENDING: &str = "counters.sending";
#[doc(hidden)]
pub const STATE: &str = "state.json";

pub fn dir() -> PathBuf {
    crate::settings::settings_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir)
        .join("telemetry")
}

/// The random install ID, created on first use. Never tied to an account.
pub fn install_id() -> String {
    if let Some(id) = read_install_id() {
        return id;
    }
    let id = uuid::Uuid::new_v4().to_string();
    let dir = dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(INSTALL_ID), &id);
    id
}

#[doc(hidden)]
pub fn read_install_id() -> Option<String> {
    let text = std::fs::read_to_string(dir().join(INSTALL_ID)).ok()?;
    uuid::Uuid::parse_str(text.trim())
        .ok()
        .map(|id| id.to_string())
}

/// A new install ID next time; unsent rollups (which carry the old one) and
/// pending counts are dropped.
pub fn reset() -> String {
    note_opt_out();
    let _ = std::fs::remove_file(dir().join(INSTALL_ID));
    let _ = std::fs::remove_file(dir().join(COUNTERS));
    let _ = std::fs::remove_file(dir().join(SENDING));
    let mut state = State::load();
    state.queues.statsig.clear();
    state.save();
    install_id()
}

/// Count one event locally (`search`, `bug_report`, `window_opened`,
/// `agent:<id>`). A no-op when telemetry is off. Never blocks on the network.
pub fn bump(name: &str) {
    append_counter(name, VERSION);
}

/// Append a diagnostic sample without changing the last CLI version.
/// Persist only the UTC day and an optional duration bucket.
pub fn sample(labels: &str, elapsed_ms: Option<u64>) {
    sample_at(labels, elapsed_ms, std::time::SystemTime::now());
}

/// Attribute a delayed observation to the day the action happened.
pub fn sample_at(labels: &str, elapsed_ms: Option<u64>, at: std::time::SystemTime) {
    let Ok(since_epoch) = at.duration_since(std::time::UNIX_EPOCH) else {
        return;
    };
    let day = since_epoch.as_secs() / 86_400;
    let bucket = elapsed_ms.map_or_else(
        || "-".to_owned(),
        |ms| {
            LATENCY_BOUNDS
                .partition_point(|bound| ms >= *bound)
                .to_string()
        },
    );
    append_counter(&format!("{labels}|{day}:{bucket}"), "");
}

pub const LATENCY_BOUNDS: [u64; 6] = [100, 500, 1000, 5000, 30000, 120000];

fn append_counter(name: &str, version: &str) {
    if !enabled() || name.is_empty() || name.contains(['\n', '\t']) {
        return;
    }
    let _ = std::fs::create_dir_all(dir());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir().join(COUNTERS))
    {
        let _ = file.write_all(format!("{name}\t{version}\n").as_bytes());
    }
}

/// Show-once marker for a surface (`cli`, `window`). True the first time.
pub fn take_notice(surface: &str) -> bool {
    if !enabled() || notice_seen(surface) {
        return false;
    }
    mark_notice(surface);
    true
}

pub fn notice_seen(surface: &str) -> bool {
    dir().join(format!("notice_{surface}")).exists()
}

pub fn mark_notice(surface: &str) {
    let _ = std::fs::create_dir_all(dir());
    let _ = std::fs::write(dir().join(format!("notice_{surface}")), "");
}

/// Counts from `counters.log` plus the newest CLI version that wrote one.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Counters {
    pub counts: BTreeMap<String, u64>,
    pub cli_version: Option<String>,
}

#[doc(hidden)]
pub fn parse_counters(text: &str, into: &mut Counters) {
    for line in text.lines() {
        let mut parts = line.splitn(2, '\t');
        let Some(name) = parts.next().filter(|n| !n.is_empty()) else {
            continue;
        };
        *into.counts.entry(name.to_string()).or_default() += 1;
        if let Some(version) = parts.next().filter(|v| !v.is_empty()) {
            into.cli_version = Some(version.to_string());
        }
    }
}

/// Read the counters. `consume` moves them aside first (atomic rename), so
/// later CLI appends start a new file and nothing is counted twice.
#[doc(hidden)]
pub fn read_counters(consume: bool) -> Counters {
    let dir = dir();
    let mut counters = Counters::default();
    if consume {
        let _ = std::fs::rename(dir.join(COUNTERS), dir.join(SENDING));
        if let Ok(text) = std::fs::read_to_string(dir.join(SENDING)) {
            parse_counters(&text, &mut counters);
        }
        let _ = std::fs::remove_file(dir.join(SENDING));
    } else {
        for name in [SENDING, COUNTERS] {
            if let Ok(text) = std::fs::read_to_string(dir.join(name)) {
                parse_counters(&text, &mut counters);
            }
        }
    }
    counters
}

/// Gateway-owned state.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub last_day: Option<String>,
    #[serde(default)]
    pub last_rollup_ms: Option<u64>,
    #[serde(default)]
    pub last_version: Option<String>,
    /// Connector-shipped or marketplace skill names seen on any instance.
    #[serde(default)]
    pub known_skills: BTreeSet<String>,
    #[doc(hidden)]
    #[serde(default)]
    pub queues: Queues,
}

// Keep the existing state shape so the current destination's queued days survive upgrades.
#[doc(hidden)]
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Queues {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statsig: Vec<Vec<Value>>,
}

impl State {
    pub fn load() -> Self {
        Self::parse(&std::fs::read(dir().join(STATE)).unwrap_or_default())
    }

    #[doc(hidden)]
    pub fn parse(bytes: &[u8]) -> Self {
        serde_json::from_slice(bytes).unwrap_or_default()
    }

    pub fn save(&self) {
        let dir = dir();
        if std::fs::create_dir_all(&dir).is_ok()
            && let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&dir)
            && serde_json::to_writer_pretty(&mut tmp, self).is_ok()
        {
            let _ = tmp.persist(dir.join(STATE));
        }
    }
}
