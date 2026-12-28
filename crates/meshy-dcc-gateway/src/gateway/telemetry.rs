//! Anonymous, aggregate usage telemetry (see `docs/telemetry.md`).
//!
//! The CLI only appends a line to `counters.log`; the long-lived gateway rolls
//! the day up from what it already keeps (persisted tool-call traces, live
//! instances, install receipts) once a day and retries pending sends.
//! Nothing here sends content: every field is a count, a version, an OS/arch,
//! a host type, or a skill name whose folder is inside an installed connector's
//! package folder or that was installed from the marketplace (anything else is
//! sent as `custom`).
//!
//! Files live next to `settings.json` (`~/.meshy-dcc/telemetry/`):
//! `install_id`, `counters.log` (CLI appends), `state.json` (gateway only),
//! `notice_cli` / `notice_window` (first-run notice markers).

// The rollup and its loop need the admin state; without it only the switches remain.
#![cfg_attr(not(feature = "admin"), allow(dead_code))]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

pub use meshy_dcc_updater::telemetry::{CI_VARS, read_counters, sample_at};
#[allow(unused_imports)]
pub(crate) use meshy_dcc_updater::telemetry::{
    COUNTERS, INSTALL_ID, Queues, SENDING, STATE, note_opt_out, opt_out_generation, parse_counters,
    read_install_id,
};
pub use meshy_dcc_updater::telemetry::{
    Counters, DELAY_ENV, DOCS_URL, ENV, HOST_ENV, NOTICE, SETTING, STATSIG_CLIENT_KEY,
    STATSIG_HOST, State, VERSION, bump, destination_url, dir, disabled_reason,
    disabled_reason_from, enabled, install_id, mark_notice, notice_seen, reset, set_enabled,
    take_notice,
};

const SEND_TIMEOUT: Duration = Duration::from_secs(10);
// Give the first send time to finish before a gateway waiting for its first host idles out.
const DEFAULT_DELAY: Duration = Duration::from_secs(5 * 60);
const TICK: Duration = Duration::from_secs(60 * 60);
/// Days of unsent rollups kept before the oldest is dropped.
const MAX_QUEUED_DAYS: usize = 3;
const MAX_CALL_GROUPS: usize = 200;

// ── rollup ───────────────────────────────────────────────────────────────────

/// One finished tool call, already reduced to what may leave the machine.
#[derive(Debug, Clone)]
pub struct CallSample {
    pub dcc_type: String,
    /// Raw skill name from the tool slug; mapped to `custom` unless known.
    pub skill: Option<String>,
    pub outcome: &'static str,
    pub total_ms: u64,
}

/// Everything the daily event is built from.
#[derive(Debug, Clone, Default)]
pub struct RollupInput {
    pub calls: Vec<CallSample>,
    /// `(dcc_type, host version)` per live instance.
    pub instances: Vec<(String, Option<String>)>,
    /// `(dcc_type, adapter version)` per installed connector.
    pub connectors: Vec<(String, String)>,
    pub known_skills: BTreeSet<String>,
    pub counters: Counters,
    pub window_hours: u64,
    pub persistent: bool,
}

/// A plain identifier (host type, agent id, skill name), or `other`.
fn ident(raw: &str) -> String {
    let value = raw.trim().to_ascii_lowercase().replace('_', "-");
    if !value.is_empty()
        && value.len() <= 48
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        value
    } else {
        "other".to_string()
    }
}

/// A version string such as `0.2.2` or `2022.3.1f1`, or `other`.
fn version_text(raw: &str) -> String {
    let value = raw.trim();
    if value.starts_with(|c: char| c.is_ascii_digit())
        && value.len() <= 32
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
    {
        value.to_string()
    } else {
        "other".to_string()
    }
}

/// Host types from the bundled catalog; anything else is `other`.
static HOST_TYPES: std::sync::LazyLock<BTreeSet<String>> = std::sync::LazyLock::new(|| {
    meshy_dcc_catalog::load_from_str(include_str!("../../../../meshy-dcc-catalog.yml"))
        .unwrap_or_default()
        .into_iter()
        .flat_map(|entry| entry.dcc)
        .map(|dcc| dcc.to_ascii_lowercase())
        .collect()
});

pub fn host_type(raw: &str) -> String {
    let value = raw.trim().to_ascii_lowercase();
    if HOST_TYPES.contains(&value) {
        value
    } else {
        "other".to_string()
    }
}

/// Host major version: the leading digits (`4.5.2` → `4`, `2022.3` → `2022`).
fn host_major(raw: Option<&str>) -> String {
    let digits: String = raw
        .unwrap_or_default()
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .take(6)
        .collect();
    if digits.is_empty() {
        "unknown".into()
    } else {
        digits
    }
}

pub fn normalize_skill(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('_', "-")
}

const BUCKETS: [&str; 7] = [
    "<100ms",
    "100-500ms",
    "0.5-1s",
    "1-5s",
    "5-30s",
    "30s-2m",
    ">2m",
];

fn latency_bucket(ms: u64) -> &'static str {
    BUCKETS[meshy_dcc_updater::telemetry::LATENCY_BOUNDS.partition_point(|bound| ms >= *bound)]
}

#[derive(Default)]
struct Samples {
    count: u64,
    buckets: [u64; BUCKETS.len()],
}

impl Samples {
    fn summarize(self, mut row: Value) -> Value {
        row["count"] = json!(self.count);
        let timed: u64 = self.buckets.iter().sum();
        if timed > 0 {
            let quantile = |p: f64| {
                let mut rank = ((timed - 1) as f64 * p).round() as u64;
                for (n, label) in self.buckets.into_iter().zip(BUCKETS) {
                    if rank < n {
                        return label;
                    }
                    rank -= n;
                }
                BUCKETS[0]
            };
            row["p50"] = json!(quantile(0.50));
            row["p95"] = json!(quantile(0.95));
            row["latency_buckets"] = json!(self.buckets);
        }
        row
    }
}

fn truncation_marker(rows: &[Value], limit: usize) -> Value {
    let mut totals = json!({});
    let mut dropped = 0;
    for (i, row) in rows.iter().enumerate() {
        let count = row["count"].as_u64().unwrap();
        if i >= limit {
            dropped += count;
        }
        let source = &mut totals[row["source"].as_str().unwrap()];
        let parent = match row["phase"].as_str() {
            Some(phase) => &mut source[phase],
            None => source,
        };
        let total = &mut parent[row["outcome"].as_str().unwrap()];
        *total = json!(total.as_u64().unwrap_or(0) + count);
    }
    json!({
        "activity_day": rows[0]["activity_day"],
        "truncated": true,
        "count": dropped,
        "dropped_groups": rows.len() - limit,
        "dropped_count": dropped,
        "totals": totals,
    })
}

/// Group validated dimensions by UTC activity day. Keep the most frequent
/// groups per day and account for the long tail in one additional row.
pub fn sample_rows(
    counters: &Counters,
    prefix: &str,
    event: &'static str,
    limit: usize,
    decode: impl Fn(&[&str]) -> Option<Value>,
) -> Vec<(&'static str, Value)> {
    let mut days = BTreeMap::new();
    for (name, count) in &counters.counts {
        let Some((labels, bucket)) = name.strip_prefix(prefix).and_then(|s| s.rsplit_once('|'))
        else {
            continue;
        };
        let (date, bucket) = match bucket.split_once(':') {
            Some((days, index)) => {
                let Ok(days) = days.parse::<u32>() else {
                    continue;
                };
                // Bound the date to four-digit years.
                if days > 2_932_896 {
                    continue;
                }
                (day(u64::from(days) * 86_400_000), index)
            }
            // Older local counters did not record an activity day.
            None => ("unknown".into(), bucket),
        };
        let index = if bucket == "-" {
            None
        } else {
            let Some(index) = bucket.parse::<usize>().ok().filter(|i| *i < BUCKETS.len()) else {
                continue;
            };
            Some(index)
        };
        let Some(mut row) = decode(&labels.split('|').collect::<Vec<_>>()) else {
            continue;
        };
        row["activity_day"] = json!(date);
        let groups = days.entry(date).or_insert_with(BTreeMap::new);
        let (_, samples) = groups
            .entry(row.to_string())
            .or_insert_with(|| (row, Samples::default()));
        samples.count += count;
        if let Some(index) = index {
            samples.buckets[index] += count;
        }
    }
    let mut result = Vec::new();
    for groups in days.into_values() {
        let mut rows: Vec<_> = groups
            .into_values()
            .map(|(row, samples)| samples.summarize(row))
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r["count"].as_u64()));
        if rows.len() > limit {
            let marker = truncation_marker(&rows, limit);
            rows.truncate(limit);
            rows.push(marker);
        }
        result.extend(rows.into_iter().map(|row| (event, row)));
    }
    result
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

/// The `meshy_dcc_daily_usage` properties. Pure: everything comes from `input`.
pub fn daily_properties(input: &RollupInput) -> Value {
    let mut groups: BTreeMap<(String, String, &'static str), Vec<u64>> = BTreeMap::new();
    for call in &input.calls {
        let skill = call
            .skill
            .as_deref()
            .map(normalize_skill)
            .filter(|s| input.known_skills.contains(s))
            .map(|s| ident(&s))
            .unwrap_or_else(|| "custom".to_string());
        groups
            .entry((host_type(&call.dcc_type), skill, call.outcome))
            .or_default()
            .push(call.total_ms);
    }
    let mut tool_calls: Vec<Value> = groups
        .into_iter()
        .map(|((dcc_type, skill, outcome), mut ms)| {
            ms.sort_unstable();
            json!({
                "dcc_type": dcc_type,
                "skill": skill,
                "outcome": outcome,
                "count": ms.len(),
                "p50": latency_bucket(percentile(&ms, 0.5)),
                "p95": latency_bucket(percentile(&ms, 0.95)),
            })
        })
        .collect();
    tool_calls.sort_by_key(|row| std::cmp::Reverse(row["count"].as_u64().unwrap_or(0)));
    tool_calls.truncate(MAX_CALL_GROUPS);

    let mut instances: BTreeMap<(String, String), u64> = BTreeMap::new();
    for (dcc_type, version) in &input.instances {
        *instances
            .entry((host_type(dcc_type), host_major(version.as_deref())))
            .or_default() += 1;
    }
    let connectors: BTreeSet<(String, String)> = input
        .connectors
        .iter()
        .map(|(dcc, version)| (host_type(dcc), version_text(version)))
        .collect();
    let count = |name: &str| input.counters.counts.get(name).copied().unwrap_or(0);
    let agents: BTreeSet<String> = input
        .counters
        .counts
        .keys()
        .filter_map(|key| key.strip_prefix("agent:"))
        .map(ident)
        .collect();

    json!({
        "schema": 1,
        // Snapshot of persistence configuration, not evidence of OS auto-start.
        "service_mode": if input.persistent {"daemon"} else {"ephemeral"},
        "window_hours": input.window_hours,
        "cli_version": input.counters.cli_version.as_deref().map(version_text),
        "server_version": VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "connectors": connectors.into_iter()
            .map(|(dcc_type, version)| json!({"dcc_type": dcc_type, "version": version}))
            .collect::<Vec<_>>(),
        "instances": instances.into_iter()
            .map(|((dcc_type, major), count)| json!({"dcc_type": dcc_type, "host_major": major, "count": count}))
            .collect::<Vec<_>>(),
        "tool_calls_total": input.calls.len(),
        "tool_calls": tool_calls,
        "searches": count("search"),
        "bug_reports_sent": count("bug_report"),
        "agents": agents,
        "window_opened": count("window_opened") > 0,
    })
}

fn iso_utc(ms: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn day(ms: u64) -> String {
    iso_utc(ms)[..10].to_string()
}

fn events(today: &[(&'static str, Value)], install_id: &str, now_ms: u64) -> Vec<Value> {
    today
        .iter()
        .flat_map(|(name, props)| statsig_events(name, props, install_id, now_ms))
        .collect()
}

/// Exercise the real registered providers and wire format from extension
/// tests without linking any extension into the gateway.
#[cfg(any(test, feature = "test-support"))]
pub fn assert_private_rollup(input: &RollupInput, forbidden: &[&str]) -> Vec<Value> {
    let id = "11111111-2222-4333-8444-555555555555";
    let today = today_events(&State::default(), input);
    let events = events(&today, id, 1_800_000_000_000);
    assert_private_events(&events, id, forbidden);
    for event in &events {
        assert_eq!(
            event["metadata"]["rolled_up_at"],
            "2027-01-15T08:00:00.000Z"
        );
    }
    events
}

#[cfg(any(test, feature = "test-support"))]
fn assert_private_events(events: &[Value], id: &str, forbidden: &[&str]) {
    let text = serde_json::to_string(events).unwrap();
    for &secret in forbidden {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    for e in events {
        let metadata = e["metadata"].as_object().unwrap();
        assert!(metadata.values().all(Value::is_string), "{e}");
        assert!(serde_json::to_string(metadata).unwrap().len() <= 4096);
        assert!(e["eventName"].as_str().unwrap().len() <= 64);
        assert_eq!(metadata["client_type"], "meshy_dcc");

        let user = e["user"].as_object().unwrap();
        assert_eq!(
            user.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            BTreeSet::from(["appVersion", "customIDs", "statsigEnvironment"])
        );
        assert_eq!(user["customIDs"], json!({"dcc_install_id": id}));
    }
}

/// Payload version carried in `meta.schema_version`.
const SCHEMA_VERSION: u64 = 2;

/// One event in the shape of Statsig's `log_event`. Metadata values are
/// strings (lists as JSON text, `null` left out). Each `tool_calls` row becomes
/// its own `meshy_dcc_tool_calls` event with its count as `value`, which keeps
/// every event's metadata small.
fn statsig_events(name: &str, props: &Value, install_id: &str, now_ms: u64) -> Vec<Value> {
    let mut props = props.clone();
    if let Some(count) = props.as_object_mut().and_then(|map| map.remove("count")) {
        let mut key = props.clone();
        if let Some(map) = key.as_object_mut() {
            // Counts and distributions are measurements, not row dimensions.
            for key in [
                "p50",
                "p95",
                "latency_buckets",
                "dropped_groups",
                "dropped_count",
                "totals",
            ] {
                map.remove(key);
            }
        }
        return vec![wire_event(
            name,
            Some(count),
            &props,
            &key.to_string(),
            install_id,
            now_ms,
        )];
    }
    let rows = props
        .as_object_mut()
        .and_then(|map| map.remove("tool_calls"))
        .and_then(|rows| rows.as_array().cloned())
        .unwrap_or_default();
    let mut events = vec![wire_event(name, None, &props, "", install_id, now_ms)];
    for mut row in rows {
        let count = row.as_object_mut().and_then(|map| map.remove("count"));
        let key = format!("{}/{}/{}", row["dcc_type"], row["skill"], row["outcome"]);
        events.push(wire_event(
            "meshy_dcc_tool_calls",
            count,
            &row,
            &key,
            install_id,
            now_ms,
        ));
    }
    events
}

/// `meta.event_id` is a UUID v5 of the install ID, day, event and row, so a
/// retry keeps the same IDs for deduplication.
fn wire_event(
    name: &str,
    value: Option<Value>,
    props: &Value,
    row: &str,
    install_id: &str,
    now_ms: u64,
) -> Value {
    let seed = format!("meshy-dcc:{install_id}:{}:{name}:{row}", day(now_ms));
    let event_id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, seed.as_bytes());
    let mut metadata: serde_json::Map<String, Value> = props
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| {
            let text = v.as_str().map_or_else(|| v.to_string(), str::to_string);
            (k.clone(), Value::String(text))
        })
        .collect();
    if let Some(count) = &value {
        metadata.insert("event_value".into(), Value::String(count.to_string()));
    }
    metadata.insert("client_type".into(), json!("meshy_dcc"));
    metadata.insert("rolled_up_at".into(), json!(iso_utc(now_ms)));
    let meta = json!({"event_id": event_id, "schema_version": SCHEMA_VERSION});
    metadata.insert("meta".into(), json!(meta.to_string()));
    let mut event = json!({
        "eventName": name,
        "time": now_ms,
        "metadata": metadata,
        "user": {
            "customIDs": {"dcc_install_id": install_id},
            "appVersion": VERSION,
            "statsigEnvironment": {"tier": "production"},
        },
    });
    if let Some(value) = value {
        event["value"] = value;
    }
    event
}

fn platform() -> Value {
    json!({"server_version": VERSION, "os": std::env::consts::OS, "arch": std::env::consts::ARCH})
}

/// Version changes and daily counts. The first start has its own send.
pub fn today_events(state: &State, input: &RollupInput) -> Vec<(&'static str, Value)> {
    let mut events = Vec::new();
    if let Some(previous) = state.last_version.as_deref().filter(|v| *v != VERSION) {
        let mut props = platform();
        props["from_version"] = json!(version_text(previous));
        events.push(("meshy_dcc_updated", props));
    }
    events.push(("meshy_dcc_daily_usage", daily_properties(input)));
    #[cfg(feature = "admin")]
    events.extend(sample_rows(
        &input.counters,
        "install|",
        "meshy_dcc_connector_installs",
        100,
        meshy_dcc_ops::connectors::usage::decode,
    ));
    for extension in super::extension::registered_loopback_extensions() {
        events.extend(extension.telemetry_rows(&input.counters));
    }
    events
}

fn queue_batch(st: &mut State, batch: Vec<Value>, now: u64) {
    let queue = &mut st.queues.statsig;
    // A failed first-start send shares its day with the later daily rollup.
    if let Some(last) = queue.last_mut()
        && last
            .first()
            .and_then(|event| event["metadata"]["rolled_up_at"].as_str())
            .is_some_and(|time| time.starts_with(&day(now)))
    {
        last.extend(batch);
    } else {
        queue.push(batch);
    }
    let overflow = queue.len().saturating_sub(MAX_QUEUED_DAYS);
    queue.drain(..overflow);
}

fn enqueue(st: &mut State, today: &[(&'static str, Value)], install_id: &str, now: u64) {
    queue_batch(st, events(today, install_id, now), now);
    st.last_day = Some(day(now));
    st.last_rollup_ms = Some(now);
    st.last_version = Some(VERSION.to_string());
}

fn build_request(st: &State, sent_at: u64) -> Value {
    let events: Vec<_> = st
        .queues
        .statsig
        .iter()
        .flatten()
        .filter_map(|event| {
            let mut event = event.as_object()?.clone();
            // Older entries stored the rollup time in the event envelope.
            let rolled_up_at = event.get("time").and_then(Value::as_u64);
            if let Some(rolled_up_at) = rolled_up_at
                && let Some(metadata) = event.get_mut("metadata").and_then(Value::as_object_mut)
                && !metadata.contains_key("rolled_up_at")
            {
                metadata.insert("rolled_up_at".into(), json!(iso_utc(rolled_up_at)));
            }
            event.insert("time".into(), json!(sent_at));
            Some(event)
        })
        .collect();
    json!({
        "sink": "statsig",
        "url": destination_url(),
        "headers": {
            "statsig-api-key": STATSIG_CLIENT_KEY,
            "statsig-client-time": sent_at.to_string(),
        },
        "body": {"events": events},
    })
}

/// POST one request with a short timeout. True when it
/// is done with: accepted, or rejected as a request (4xx other than 408/429),
/// which sending again would not change. Other failures keep the queue for retry.
async fn post(request: &Value) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .timeout(SEND_TIMEOUT)
        .user_agent(format!("meshy-dcc/{VERSION}"))
        .build()
    else {
        return false;
    };
    let mut builder = client
        .post(request["url"].as_str().unwrap_or_default())
        .json(&request["body"]);
    for (key, value) in request["headers"].as_object().into_iter().flatten() {
        builder = builder.header(key, value.as_str().unwrap_or_default());
    }
    match builder.send().await {
        Ok(response) => {
            let status = response.status();
            status.is_success()
                || (status.is_client_error() && !matches!(status.as_u16(), 408 | 429))
        }
        Err(_) => false,
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The CLI's install receipts, as written (`<data dir>/installs/*.json`).
fn receipts() -> Vec<Value> {
    let data = std::env::var_os("MESHY_DCC_DATA_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::data_dir().map(|d| d.join("meshy-dcc")));
    let Some(Ok(entries)) = data.map(|d| std::fs::read_dir(d.join("installs"))) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok())
        .collect()
}

/// Installed connectors from the install receipts.
fn installed_connectors() -> Vec<(String, String)> {
    receipts()
        .iter()
        .filter_map(|value| {
            Some((
                value["dcc_type"].as_str()?.to_string(),
                value["adapter_version"].as_str()?.to_string(),
            ))
        })
        .collect()
}

/// Where each installed connector's package was extracted, from the receipts.
/// Connectors the host installs itself (Blender) record none.
fn package_dirs() -> Vec<PathBuf> {
    package_dirs_of(&receipts())
}

fn package_dirs_of(receipts: &[Value]) -> Vec<PathBuf> {
    receipts
        .iter()
        .filter_map(|value| value["package_dir"].as_str().map(PathBuf::from))
        .collect()
}

/// A path as it is compared: symlinks, `..`, Windows `\\?\` and 8.3 names
/// resolved by the file system. Lowercased on Windows and macOS, whose usual
/// file systems ignore case; Linux keeps it. `None` when the path is gone.
fn comparable(path: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(path).ok()?;
    if cfg!(any(windows, target_os = "macos")) {
        Some(PathBuf::from(real.to_string_lossy().to_lowercase()))
    } else {
        Some(real)
    }
}

/// The names (normalized) of the `(name, skill folder)` pairs whose folder is
/// strictly inside one of `package_dirs`. Compared by path component, so a
/// sibling such as `<package>-old` does not count. A folder or package that
/// cannot be resolved does not count either.
pub fn connector_skill_names(
    skills: &[(String, PathBuf)],
    package_dirs: &[PathBuf],
) -> BTreeSet<String> {
    let packages: Vec<PathBuf> = package_dirs.iter().filter_map(|p| comparable(p)).collect();
    skills
        .iter()
        .filter(|(_, dir)| {
            comparable(dir)
                .is_some_and(|dir| packages.iter().any(|p| dir != *p && dir.starts_with(p)))
        })
        .map(|(name, _)| normalize_skill(name))
        .collect()
}

/// The skill folder in the gateway's reply to a targeted `get_skill_info`
/// (`{"instances":[{"result":"<the skill's detail as JSON text>"}]}`). It must
/// be absolute: a relative path cannot be resolved from here.
fn skill_folder_in(reply: &str) -> Option<PathBuf> {
    let reply: Value = serde_json::from_str(reply).ok()?;
    let detail: Value = serde_json::from_str(reply["instances"][0]["result"].as_str()?).ok()?;
    let path = PathBuf::from(detail["skill_path"].as_str()?);
    path.is_absolute().then_some(path)
}

/// Map a finished call to `ok`, `timeout`, `unknown` or `error`.
pub fn outcome(ok: bool, output: Option<&str>) -> &'static str {
    if ok {
        return "ok";
    }
    let Some(text) = output else {
        return "unknown";
    };
    if serde_json::from_str::<Value>(text).is_ok_and(|value| output_timed_out(&value, 0)) {
        "timeout"
    } else {
        "error"
    }
}

const TIMEOUT_SPAN_ATTRIBUTE: &str = "timed_out";

/// Keep the classification when the response JSON exceeds the trace cap.
pub(crate) fn capture_timeout_if_truncated(
    span: crate::gateway::admin::trace::TraceSpan,
    is_error: bool,
    output: &str,
    truncated: bool,
) -> crate::gateway::admin::trace::TraceSpan {
    if is_error && truncated && outcome(false, Some(output)) == "timeout" {
        span.with_attr(TIMEOUT_SPAN_ATTRIBUTE, true)
    } else {
        span
    }
}

/// Match only the known result envelopes and stable error fields. A generic
/// JSON-RPC server error needs the sidecar's accompanying deadline kind.
fn output_timed_out(result: &Value, depth: u8) -> bool {
    if depth > 4 || result["success"].as_bool() == Some(true) {
        return false;
    }
    let error = &result["error"];
    let backend_error = &error["backend"]["error_body"];
    // The sidecar also uses `not-applied` when the host could not be reached.
    // That response has transport details, unlike a deadline before dispatch.
    let deadline_kind = |body: &Value| match body["kind"].as_str() {
        Some("outcome-unknown" | "cancelled") => true,
        Some("not-applied") => body.get("detail").is_none(),
        _ => false,
    };
    if error["code"].as_i64() == Some(-32000) && deadline_kind(&error["data"])
        || deadline_kind(error) && backend_error.get("detail").is_none()
        || deadline_kind(backend_error)
    {
        return true;
    }

    let skill_error = &result["_meta"]["dcc.error"];
    if [
        error,
        &error["code"],
        &result["code"],
        &result["context"]["error_type"],
        &skill_error["type"],
        &skill_error["code"],
        &backend_error["context"]["code"],
    ]
    .into_iter()
    .any(|code| {
        matches!(
            code.as_str(),
            Some(
                "BridgeTimeoutError"
                    | "TimeoutError"
                    | "timeout"
                    | "TIMEOUT"
                    | "NOT_APPLIED"
                    | "OUTCOME_UNKNOWN"
                    | "REQUEST_CANCELLED"
                    | "SPLIT_PHASE_TIMEOUT"
                    | "SPLIT_PHASE_CANCELLED"
            )
        )
    }) {
        return true;
    }

    let batch_timed_out = result["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["ok"].as_bool() == Some(false))
        .flat_map(|item| {
            ["result", "error"]
                .into_iter()
                .filter_map(move |key| item.get(key))
        })
        .any(|value| output_timed_out(value, depth + 1));
    batch_timed_out
        || [
            "output",
            "result",
            "structuredContent",
            "structured_content",
        ]
        .iter()
        .filter_map(|key| result.get(key))
        .any(|value| output_timed_out(value, depth + 1))
        || result["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "text")
            .filter_map(|item| item["text"].as_str())
            .filter_map(|text| serde_json::from_str::<Value>(text).ok())
            .any(|value| output_timed_out(&value, depth + 1))
}

/// Skill name from a slug such as `blender.1a2b3c4d.blender_interchange__import_file`.
pub fn skill_of(tool_slug: &str) -> Option<String> {
    let backend = tool_slug.rsplit('.').next().unwrap_or(tool_slug);
    backend.split_once("__").map(|(skill, _)| skill.to_string())
}

// ── gateway side ─────────────────────────────────────────────────────────────

#[cfg(feature = "admin")]
pub use gateway_side::*;

#[cfg(feature = "admin")]
mod gateway_side {
    use super::*;
    use crate::gateway::admin::state::AdminState;

    /// The folder a live instance loaded a skill from, as its own
    /// `get_skill_info` reports it (the registry rows, the capability index and
    /// `list_skills` do not carry it). `None` when the instance does not answer.
    async fn skill_folder(state: &AdminState, instance: uuid::Uuid, name: &str) -> Option<PathBuf> {
        let args = json!({"skill_name": name, "instance_id": instance.to_string()});
        let (reply, is_error) = crate::gateway::aggregator::skill_mgmt_dispatch(
            &state.gateway,
            "get_skill_info",
            &args,
        )
        .await;
        (!is_error).then(|| skill_folder_in(&reply)).flatten()
    }

    /// Skill names that may be sent: marketplace ones, and those a live
    /// instance loaded from inside an installed connector's package folder.
    /// Names in `known` are not asked about again, so after the first pass
    /// only skills that are not connector-shipped cost a call.
    pub async fn current_known_skills(
        state: &AdminState,
        known: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let (mut found, packages) = tokio::task::spawn_blocking(|| {
            let found: BTreeSet<String> =
                crate::gateway::admin::application::skill_library::marketplace_skill_names()
                    .iter()
                    .map(|n| normalize_skill(n))
                    .collect();
            (found, package_dirs())
        })
        .await
        .unwrap_or_default();
        if packages.is_empty() {
            return found;
        }
        let listed = crate::gateway::aggregator::list_skills_by_instance(&state.gateway).await;
        let asked: BTreeSet<(uuid::Uuid, String)> = listed
            .into_iter()
            .flat_map(|(instance, _, rows)| {
                rows.unwrap_or_default()
                    .into_iter()
                    .filter_map(move |row| Some((instance, row.get("name")?.as_str()?.to_string())))
            })
            .filter(|(_, name)| !known.contains(&normalize_skill(name)))
            .collect();
        let folders = futures::future::join_all(
            asked
                .iter()
                .map(|(instance, name)| skill_folder(state, *instance, name)),
        )
        .await;
        let skills: Vec<(String, PathBuf)> = asked
            .into_iter()
            .zip(folders)
            .filter_map(|((_, name), folder)| Some((name, folder?)))
            .collect();
        let connector_skills =
            tokio::task::spawn_blocking(move || connector_skill_names(&skills, &packages))
                .await
                .unwrap_or_default();
        found.extend(connector_skills);
        found
    }

    fn collect_call_samples(
        stats: Option<&crate::gateway::admin::infra::StatsAggregator>,
        cutoff: SystemTime,
    ) -> Vec<CallSample> {
        stats
            .map(|stats| stats.traces_since(Some(cutoff)))
            .unwrap_or_default()
            .into_iter()
            .filter(|t| t.started_at >= cutoff)
            .filter_map(|t| {
                let slug = t.tool_slug.as_deref()?;
                let outcome = if !t.ok
                    && t.spans.iter().any(|span| {
                        span.attributes
                            .get(TIMEOUT_SPAN_ATTRIBUTE)
                            .and_then(Value::as_bool)
                            == Some(true)
                    }) {
                    "timeout"
                } else {
                    outcome(t.ok, t.output.as_ref().map(|o| o.content.as_str()))
                };
                Some(CallSample {
                    dcc_type: t.dcc_type.clone().unwrap_or_else(|| "unknown".into()),
                    skill: skill_of(slug),
                    outcome,
                    total_ms: t.total_ms,
                })
            })
            .collect()
    }

    async fn input(
        state: &AdminState,
        known: BTreeSet<String>,
        since_ms: u64,
        now: u64,
        counters: Counters,
    ) -> RollupInput {
        let cutoff = UNIX_EPOCH + Duration::from_millis(since_ms);
        let stats = state.stats.clone();
        let (calls, connectors) = tokio::task::spawn_blocking(move || {
            (
                collect_call_samples(stats.as_deref(), cutoff),
                installed_connectors(),
            )
        })
        .await
        .unwrap_or_default();
        let instances = state
            .gateway
            .live_instances_async()
            .await
            .into_iter()
            .filter(|e| !e.dcc_type.starts_with("__"))
            .map(|e| (e.dcc_type, e.version))
            .collect();
        RollupInput {
            calls,
            instances,
            connectors,
            known_skills: known,
            counters,
            persistent: state.gateway.gateway_persist,
            window_hours: now.saturating_sub(since_ms).div_ceil(3_600_000),
        }
    }

    #[cfg(test)]
    #[tokio::test]
    async fn truncated_timeout_span_survives_trace_readback() {
        use crate::gateway::admin::trace::{
            DispatchTrace, MAX_OUTPUT_BYTES, TraceLog, TracePayload, TraceSpan,
        };
        use crate::gateway::handlers::test_gateway_state;
        use std::sync::Arc;

        let raw = json!({"data": "x".repeat(MAX_OUTPUT_BYTES), "error": "BridgeTimeoutError"})
            .to_string();
        let output = TracePayload::from_str(&raw, MAX_OUTPUT_BYTES);
        assert!(output.truncated);
        assert_eq!(outcome(false, Some(&output.content)), "error");
        let span = capture_timeout_if_truncated(
            TraceSpan::new("response", 0, 0).with_error(),
            true,
            &raw,
            output.truncated,
        );
        let trace: DispatchTrace = serde_json::from_value(json!({
            "request_id": "truncated-timeout",
            "method": "tools/call",
            "tool_slug": "blender.fixture__inspect",
            "dcc_type": "blender",
            "started_at": now_ms(),
            "total_ms": 1,
            "ok": false,
            "spans": [span],
            "output": output
        }))
        .unwrap();

        let log = Arc::new(TraceLog::new(10));
        #[cfg(feature = "admin-persist-sqlite")]
        let dir = tempfile::tempdir().unwrap();
        #[cfg(feature = "admin-persist-sqlite")]
        let reader = {
            use crate::gateway::admin::sqlite_lane::AdminSqliteLane;
            let lane = AdminSqliteLane::spawn(dir.path().join("admin.sqlite"), 30).unwrap();
            lane.try_persist_trace(&trace);
            assert!(lane.flush());
            Some(lane.reader())
        };
        #[cfg(not(feature = "admin-persist-sqlite"))]
        let reader = {
            log.push(trace);
            None
        };
        let state = AdminState::new(test_gateway_state(VERSION)).with_trace_log(log, reader);
        let rollup = input(&state, BTreeSet::new(), 0, now_ms(), Counters::default()).await;
        assert_eq!(rollup.calls.len(), 1);
        assert_eq!(rollup.calls[0].outcome, "timeout");
    }

    fn window_start(st: &State, now: u64) -> u64 {
        st.last_rollup_ms
            .filter(|&ms| ms < now)
            .unwrap_or(now.saturating_sub(24 * 3_600_000))
    }

    fn rolled_up_today(st: &State, now: u64) -> bool {
        st.last_day.as_deref() == Some(day(now).as_str())
    }

    /// What the next send would post, without changing anything.
    pub async fn preview(state: &AdminState, now: u64) -> Vec<Value> {
        let mut st = tokio::task::spawn_blocking(State::load)
            .await
            .unwrap_or_default();
        if !rolled_up_today(&st, now) {
            let mut known = st.known_skills.clone();
            known.extend(current_known_skills(state, &st.known_skills).await);
            let counters = tokio::task::spawn_blocking(|| read_counters(false))
                .await
                .unwrap_or_default();
            let input = input(state, known, window_start(&st, now), now, counters).await;
            let today = today_events(&st, &input);
            let id = tokio::task::spawn_blocking(install_id)
                .await
                .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
            enqueue(&mut st, &today, &id, now);
        }
        if st.queues.statsig.is_empty() {
            return Vec::new();
        }
        vec![build_request(&st, now)]
    }

    fn can_send(install_id: &str) -> bool {
        enabled() && read_install_id().as_deref() == Some(install_id)
    }

    async fn can_send_async(install_id: String) -> bool {
        tokio::task::spawn_blocking(move || can_send(&install_id))
            .await
            .unwrap_or(false)
    }

    fn clear_sent_queue_if_unchanged(expected_queue: &[Vec<Value>], install_id: &str) {
        let mut current = State::load();
        // The settings or queue may have changed during the request.
        if current.queues.statsig == expected_queue && can_send(install_id) {
            current.queues.statsig.clear();
            current.save();
        }
    }

    async fn send(st: &State, install_id: &str, clock: impl FnOnce() -> u64) -> Option<Vec<Value>> {
        send_with_gate(st, install_id, clock, async {}).await
    }

    pub(super) async fn send_with_gate(
        st: &State,
        install_id: &str,
        clock: impl FnOnce() -> u64,
        after_can_send: impl std::future::Future<Output = ()>,
    ) -> Option<Vec<Value>> {
        if st.queues.statsig.is_empty() {
            return None;
        }
        let generation = opt_out_generation();
        if !can_send_async(install_id.to_string()).await || opt_out_generation() != generation {
            return None;
        }
        after_can_send.await;
        if opt_out_generation() != generation {
            return None;
        }
        let request = build_request(st, clock());
        if post(&request).await {
            let expected_queue = st.queues.statsig.clone();
            let id = install_id.to_string();
            let _ = tokio::task::spawn_blocking(move || {
                clear_sent_queue_if_unchanged(&expected_queue, &id);
            })
            .await;
        }
        Some(vec![request])
    }

    fn prepare_tick_state() -> Option<(String, State)> {
        if !enabled() {
            return None;
        }
        Some((install_id(), State::load()))
    }

    fn commit_tick_state(
        install_id: &str,
        known_skills: BTreeSet<String>,
        expected_last_rollup_ms: Option<u64>,
        rollup: Option<RollupInput>,
        now: u64,
    ) -> Option<State> {
        let mut current = State::load();
        if !can_send(install_id) {
            return None;
        }
        let previous_known_count = current.known_skills.len();
        current.known_skills.extend(known_skills);
        if let Some(mut rollup) = rollup
            && current.last_rollup_ms == expected_last_rollup_ms
        {
            rollup.counters = read_counters(true);
            let today = today_events(&current, &rollup);
            enqueue(&mut current, &today, install_id, now);
            current.save();
        } else if current.known_skills.len() != previous_known_count {
            current.save();
        }
        Some(current)
    }

    /// Roll up once per UTC day and retry pending events on every check.
    pub(super) async fn tick(
        state: &AdminState,
        mut clock: impl FnMut() -> u64,
    ) -> Option<Vec<Value>> {
        let now = clock();
        let (install_id, mut st) = tokio::task::spawn_blocking(prepare_tick_state)
            .await
            .ok()??;
        let found = current_known_skills(state, &st.known_skills).await;
        st.known_skills.extend(found);
        let rollup = if rolled_up_today(&st, now) {
            None
        } else {
            Some(
                input(
                    state,
                    st.known_skills.clone(),
                    window_start(&st, now),
                    now,
                    Counters::default(),
                )
                .await,
            )
        };
        let id_for_commit = install_id.clone();
        let known_skills = st.known_skills;
        let expected_last_rollup_ms = st.last_rollup_ms;
        let current = tokio::task::spawn_blocking(move || {
            commit_tick_state(
                &id_for_commit,
                known_skills,
                expected_last_rollup_ms,
                rollup,
                now,
            )
        })
        .await
        .ok()??;
        send(&current, &install_id, clock).await
    }

    fn pending_startup_state(persistent: bool) -> Option<(State, String)> {
        if !enabled() {
            return None;
        }
        let mut state = State::load();
        let id = install_id();
        if state.last_version.is_none() && can_send(&id) {
            let mut props = platform();
            // Snapshot of persistence configuration, not evidence of OS auto-start.
            props["launch_mode"] = json!(if persistent { "service" } else { "manual" });
            let now = now_ms();
            queue_batch(
                &mut state,
                events(&[("meshy_dcc_installed", props)], &id, now),
                now,
            );
            state.last_version = Some(VERSION.into());
            state.save();
        }
        Some((state, id))
    }

    pub(super) async fn start_delivery(persistent: bool) -> bool {
        let Ok(Some((pending_state, id))) =
            tokio::task::spawn_blocking(move || pending_startup_state(persistent)).await
        else {
            return false;
        };
        send(&pending_state, &id, now_ms).await;
        true
    }

    /// Retry pending events at startup, then roll up after a delay and check hourly.
    /// Stops when the gateway yields its port.
    pub fn spawn(state: AdminState, mut yield_rx: tokio::sync::watch::Receiver<bool>) {
        let delay = std::env::var(DELAY_ENV)
            .ok()
            .and_then(|v| v.parse().ok())
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_DELAY);
        tokio::spawn(async move {
            if *yield_rx.borrow() {
                return;
            }
            let persistent = state.gateway.gateway_persist;
            let mut started = start_delivery(persistent).await;
            let mut wait = delay;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    changed = yield_rx.changed() => {
                        if changed.is_err() || *yield_rx.borrow() { return; }
                        continue;
                    }
                }
                // The saved setting may have changed since startup.
                if !started {
                    started = start_delivery(persistent).await;
                }
                if started {
                    tick(&state, now_ms).await;
                }
                wait = TICK;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn host_type_allowlist_covers_registered_connector_hosts() {
        for dcc in ["openusd", "sketchup", "touchdesigner"] {
            assert_eq!(host_type(dcc), dcc);
        }
        assert_eq!(host_type(" TouchDesigner "), "touchdesigner");
        assert_eq!(host_type("not-a-registered-host"), "other");
    }

    #[test]
    fn opt_outs_and_ci_turn_it_off() {
        assert_eq!(disabled_reason_from(env_of(&[]), true, false), None);
        assert_eq!(
            disabled_reason_from(env_of(&[("DO_NOT_TRACK", "1")]), true, false),
            Some("DO_NOT_TRACK")
        );
        assert_eq!(
            disabled_reason_from(env_of(&[("DO_NOT_TRACK", "0")]), true, false),
            None
        );
        assert_eq!(
            disabled_reason_from(env_of(&[(ENV, "0")]), true, false),
            Some(ENV)
        );
        assert_eq!(
            disabled_reason_from(env_of(&[(ENV, "off")]), true, false),
            Some(ENV)
        );
        for var in [
            "CI",
            "GITHUB_ACTIONS",
            "GITLAB_CI",
            "BUILDKITE",
            "JENKINS_URL",
            "TF_BUILD",
        ] {
            assert_eq!(
                disabled_reason_from(env_of(&[(var, "true")]), true, false),
                Some("ci"),
                "{var}"
            );
        }
        assert_eq!(
            disabled_reason_from(env_of(&[("CI", "false")]), true, false),
            None
        );
        assert_eq!(
            disabled_reason_from(env_of(&[]), false, false),
            Some("setting")
        );
        // `MESHY_DCC_TELEMETRY=1` does not override the saved setting or CI.
        assert_eq!(
            disabled_reason_from(env_of(&[(ENV, "1")]), false, false),
            Some("setting")
        );
        assert_eq!(
            disabled_reason_from(env_of(&[(ENV, "1"), ("CI", "1")]), true, false),
            Some("ci")
        );
        assert_eq!(
            disabled_reason_from(env_of(&[]), true, true),
            Some("debug_build")
        );
        assert_eq!(
            disabled_reason_from(env_of(&[(ENV, "1")]), true, true),
            None
        );
    }

    fn seeded() -> RollupInput {
        let private = [
            "/Users/artist/secret-project/scene.blend",
            "C:\\Users\\artist\\rig.ma",
            "artist-macbook.local",
            "Hero_Rig_Final",
            "9f1c2d3e-0000-4000-8000-123456789abc",
            "req-123456",
            "make the dragon blue",
        ];
        let mut calls = Vec::new();
        for (i, secret) in private.iter().enumerate() {
            calls.push(CallSample {
                dcc_type: "blender".into(),
                skill: Some((*secret).to_string()),
                outcome: if i % 2 == 0 { "ok" } else { "error" },
                total_ms: 50 * i as u64,
            });
            calls.push(CallSample {
                dcc_type: (*secret).to_string(),
                skill: Some("blender_interchange".into()),
                outcome: "ok",
                total_ms: 10,
            });
        }
        calls.push(CallSample {
            dcc_type: "blender".into(),
            skill: Some("blender_interchange".into()),
            outcome: "timeout",
            total_ms: 40_000,
        });
        let mut counters = Counters::default();
        counters.counts.insert("search".into(), 3);
        counters.counts.insert("bug_report".into(), 1);
        counters.counts.insert("window_opened".into(), 2);
        counters.counts.insert("agent:claude-code".into(), 1);
        counters.counts.insert(format!("agent:{}", private[0]), 1);
        counters.cli_version = Some("0.2.2".into());
        RollupInput {
            calls,
            instances: private
                .iter()
                .map(|s| (s.to_string(), Some(format!("4.5 {s}"))))
                .chain([("blender".to_string(), Some("4.5.2".to_string()))])
                .collect(),
            connectors: private
                .iter()
                .map(|s| (s.to_string(), s.to_string()))
                .chain([("blender".to_string(), "0.3.1".to_string())])
                .collect(),
            known_skills: BTreeSet::from(["blender-interchange".to_string()]),
            counters,
            persistent: false,
            window_hours: 24,
        }
    }

    #[test]
    fn recent_project_paths_stay_out_of_usage_and_bug_reports() {
        let temp = tempfile::tempdir().unwrap();
        let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[(
            "MESHY_DCC_DATA_DIR",
            temp.path().to_str(),
        )]);
        let installs = temp.path().join("installs");
        std::fs::create_dir(&installs).unwrap();
        std::fs::write(
            installs.join("unity.json"),
            json!({
                "dcc_type":"unity", "adapter_version":"0.1.4", "core_version":"0.4.1",
                "installed_at":1, "project":"/private/SecretIsland"
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            installed_connectors(),
            vec![("unity".into(), "0.1.4".into())]
        );
        assert_eq!(
            meshy_dcc_ops::report::installed_connectors(),
            json!([{"dcc_type":"unity","version":"0.1.4"}])
        );
    }

    #[test]
    fn rollup_carries_counts_but_no_names_paths_or_ids() {
        let props = daily_properties(&seeded());
        let text = props.to_string();
        for secret in [
            "artist", "secret", "Users", "scene", "rig", "macbook", "Hero", "9f1c2d3e", "req-",
            "dragon", "/", "\\",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert_eq!(props["searches"], 3);
        assert_eq!(props["bug_reports_sent"], 1);
        assert_eq!(props["window_opened"], true);
        assert_eq!(props["agents"], json!(["claude-code", "other"]));
        assert_eq!(props["tool_calls_total"], 15);
        let rows = props["tool_calls"].as_array().unwrap();
        assert!(
            rows.iter()
                .all(|r| ["blender-interchange", "custom"].contains(&r["skill"].as_str().unwrap()))
        );
        assert!(
            rows.iter()
                .any(|r| r["outcome"] == "timeout" && r["p95"] == "30s-2m")
        );
        assert!(
            props["instances"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["dcc_type"] == "blender" && r["host_major"] == "4")
        );
        assert!(
            props["connectors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["version"] == "0.3.1")
        );

        // Check the serialized payload too, including the per-event size limit.
        let events = assert_private_rollup(
            &seeded(),
            &[
                "artist", "secret", "Users", "scene", "rig", "macbook", "Hero", "9f1c2d3e", "req-",
                "dragon", "/", "\\\\",
            ],
        );
        let rows = props["tool_calls"].as_array().unwrap();
        assert_eq!(events.len(), 1 + rows.len());
        assert!(
            !events[0]["metadata"]
                .as_object()
                .unwrap()
                .contains_key("tool_calls")
        );
        let calls: Vec<&Value> = events
            .iter()
            .filter(|e| e["eventName"] == "meshy_dcc_tool_calls")
            .collect();
        assert_eq!(calls.len(), rows.len());
        let counted: u64 = calls.iter().map(|e| e["value"].as_u64().unwrap()).sum();
        assert_eq!(counted, 15);
        for call in &calls {
            assert_eq!(call["metadata"]["event_value"], call["value"].to_string());
        }
        assert_eq!(
            calls[0]["metadata"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "client_type",
                "dcc_type",
                "event_value",
                "meta",
                "outcome",
                "p50",
                "p95",
                "rolled_up_at",
                "skill"
            ])
        );
    }

    /// A day sent again keeps its event IDs; every event has its own.
    #[test]
    fn statsig_event_ids_are_stable_and_distinct() {
        let today = today_events(&State::default(), &seeded());
        let ids = |now| -> Vec<String> {
            events(&today, "id-1", now)
                .iter()
                .map(|e| {
                    let meta: Value =
                        serde_json::from_str(e["metadata"]["meta"].as_str().unwrap()).unwrap();
                    assert_eq!(meta["schema_version"], 2);
                    meta["event_id"].as_str().unwrap().to_string()
                })
                .collect()
        };
        let now = 1_800_000_000_000;
        let first = ids(now);
        assert_eq!(first, ids(now + 60_000));
        assert_eq!(first.iter().collect::<BTreeSet<_>>().len(), first.len());
        assert!(first.iter().all(|id| !ids(now + 86_400_000).contains(id)));
    }

    #[test]
    fn invalid_json_falls_back_to_default_state() {
        assert_eq!(
            serde_json::to_value(State::parse(b"not json")).unwrap(),
            serde_json::to_value(State::default()).unwrap(),
        );
    }

    #[test]
    fn state_from_0_2_3_discards_legacy_queue() {
        let st = State::parse(
            br#"{"last_day":"2026-10-27","last_rollup_ms":1793090565412,"last_version":"0.2.3",
                "known_skills":["blender-interchange"],"queue":[[{"event":"obsolete"}]]}"#,
        );
        let saved = serde_json::to_value(&st).unwrap();
        assert_eq!(st.last_day.as_deref(), Some("2026-10-27"));
        assert_eq!(st.last_rollup_ms, Some(1793090565412));
        assert_eq!(st.last_version.as_deref(), Some("0.2.3"));
        assert_eq!(saved["known_skills"], json!(["blender-interchange"]));
        assert!(saved.get("queue").is_none());
        assert_eq!(saved["queues"], json!({}));
    }

    #[test]
    fn state_from_0_2_4_keeps_only_current_queue() {
        let st = State::parse(
            br#"{"last_day":"2026-11-09","last_rollup_ms":1794213765412,"last_version":"0.2.4",
                "known_skills":["blender-interchange"],"queues":{
                    "posthog":[[{"event":"obsolete"}]],
                    "statsig":[[{"eventName":"meshy_dcc_daily_usage","time":1794213765412}]]}}"#,
        );
        let saved = serde_json::to_value(&st).unwrap();
        assert_eq!(st.last_day.as_deref(), Some("2026-11-09"));
        assert_eq!(st.last_rollup_ms, Some(1794213765412));
        assert_eq!(st.last_version.as_deref(), Some("0.2.4"));
        assert_eq!(saved["known_skills"], json!(["blender-interchange"]));
        assert_eq!(
            saved["queues"],
            json!({"statsig": [[{"eventName": "meshy_dcc_daily_usage", "time": 1_794_213_765_412_u64}]]})
        );
    }

    /// A skill's name leaves the machine only when its folder is inside an
    /// installed connector's package folder; every other folder, whatever
    /// registered it, is `custom`, and no path ever appears in the event.
    #[test]
    fn skill_names_are_sent_only_for_connector_package_folders() {
        let root = tempfile::tempdir().unwrap();
        let dir = |rel: &str| {
            let path = root.path().join(rel);
            std::fs::create_dir_all(&path).unwrap();
            path
        };
        let package = dir("data/adapters/meshy-dcc-maya/0.1.0/pkg");
        let shipped = dir("data/adapters/meshy-dcc-maya/0.1.0/pkg/python/skills/maya-mesh-ops");
        // Registered with `explicit_arg`, as a connector's own skills are.
        let user = dir("home/artist/.meshy-dcc/maya/skills/hero-rig-secret");
        let project = dir("work/dragon-movie/skills/dragon-tools");
        // Shares the package folder's name as a string prefix, not as a folder.
        let sibling = dir("data/adapters/meshy-dcc-maya/0.1.0/pkg-old/skills/lookalike-skill");
        // The package folder itself is not inside itself.
        let itself = package.clone();
        let missing = package.join("python/skills/gone-skill");

        let mut skills = vec![
            ("maya_mesh_ops".to_string(), shipped.clone()),
            ("hero_rig_secret".to_string(), user),
            ("dragon_tools".to_string(), project),
            ("lookalike_skill".to_string(), sibling),
            ("package_itself".to_string(), itself),
            ("gone_skill".to_string(), missing),
            (
                "unresolved_skill".to_string(),
                PathBuf::from("pkg/python/skills/x"),
            ),
        ];
        #[cfg(unix)]
        {
            // A link inside the package that leads out of it does not count.
            let outside = dir("home/artist/linked-secret");
            std::os::unix::fs::symlink(&outside, package.join("python/skills/linked-secret"))
                .unwrap();
            skills.push((
                "linked_secret".to_string(),
                package.join("python/skills/linked-secret"),
            ));
        }
        // The same folder spelled with another case resolves only where the
        // file system ignores case (Windows, macOS); there it must match.
        let upper = root
            .path()
            .join("DATA/adapters/meshy-dcc-maya/0.1.0/pkg/python/skills/maya-mesh-ops");
        skills.push(("upper_case_spelling".to_string(), upper.clone()));

        let packages = vec![
            package.clone(),
            root.path().join("data/adapters/uninstalled"),
        ];
        let known = connector_skill_names(&skills, &packages);
        let mut expected = BTreeSet::from(["maya-mesh-ops".to_string()]);
        if upper.exists() {
            expected.insert("upper-case-spelling".to_string());
        }
        assert_eq!(known, expected);

        // The receipts name the package folders; a host-installed connector
        // (Blender's extension) records none.
        let receipts = [
            json!({"dcc_type": "maya", "adapter_version": "0.1.0", "package_dir": package}),
            json!({"dcc_type": "blender", "adapter_version": "0.1.0"}),
            json!({"dcc_type": "x", "adapter_version": "0.1.0", "package_dir": 7}),
        ];
        assert_eq!(package_dirs_of(&receipts), vec![package.clone()]);

        // The event: the connector skill by name, the rest `custom`, no path.
        let mut input = RollupInput {
            known_skills: known,
            window_hours: 24,
            ..RollupInput::default()
        };
        for (name, _) in &skills {
            input.calls.push(CallSample {
                dcc_type: "maya".into(),
                skill: Some(name.clone()),
                outcome: "ok",
                total_ms: 20,
            });
        }
        let props = daily_properties(&input);
        let rows = props["tool_calls"].as_array().unwrap();
        let named: BTreeSet<&str> = rows.iter().filter_map(|r| r["skill"].as_str()).collect();
        let mut want: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
        want.insert("custom");
        assert_eq!(named, want);
        let text = props.to_string();
        for secret in [
            "hero",
            "secret",
            "dragon",
            "lookalike",
            "artist",
            "gone",
            "itself",
            "unresolved",
            "linked",
            "adapters",
            "pkg",
            "python",
            "/",
            "\\",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert!(!text.contains(root.path().to_string_lossy().as_ref()));
    }

    #[test]
    fn the_skill_folder_comes_from_the_get_skill_info_reply() {
        let absolute = if cfg!(windows) {
            r"C:\pkg\skills\a"
        } else {
            "/pkg/skills/a"
        };
        let reply = |path: &str| {
            let detail = json!({"name": "a", "skill_path": path}).to_string();
            json!({"instances": [{"instance_id": "x", "dcc_type": "maya", "result": detail}]})
                .to_string()
        };
        assert_eq!(
            skill_folder_in(&reply(absolute)),
            Some(PathBuf::from(absolute))
        );
        // Relative or empty: it cannot be resolved from the gateway.
        assert_eq!(skill_folder_in(&reply("pkg/skills/a")), None);
        assert_eq!(skill_folder_in(&reply("")), None);
        // The instance does not know the skill, answers with no instance, or is not JSON.
        assert_eq!(
            skill_folder_in(r#"{"instances":[{"result":"Skill 'a' not found"}]}"#),
            None
        );
        assert_eq!(
            skill_folder_in(r#"{"skills":[],"total":0,"instances":[]}"#),
            None
        );
        assert_eq!(skill_folder_in("backend unreachable"), None);
    }

    #[test]
    #[cfg(feature = "admin")]
    fn install_attribution_has_bounded_private_daily_rows() {
        let mut input = seeded();
        for secret in [
            "/Users/artist/private-project",
            "secret_scene",
            "mdt_private_ticket",
            "private_token",
            "artist",
        ] {
            input.counters.counts.insert(
                format!("install|admin_ui|{secret}|error|{secret}|{secret}|0"),
                1,
            );
            input
                .counters
                .counts
                .insert(format!("install|cli|{secret}|submitted|||0"), 1);
        }
        input.counters.counts.insert(
            "install|admin_ui|blender|error|invalid_project|install:invalid_project|0".into(),
            3,
        );
        input.counters.counts.insert(
            "install|admin_ui|blender|error|invalid_project|install:invalid_project|5".into(),
            1,
        );
        let sent = events(&today_events(&State::default(), &input), "install", 1);
        for secret in [
            "artist",
            "private",
            "secret_scene",
            "userID",
            "request_id",
            "job_id",
            "instance_id",
        ] {
            assert!(!json!(sent).to_string().contains(secret));
        }
        let row = sent
            .iter()
            .find(|e| e["metadata"]["fail_reason"] == "invalid_project")
            .unwrap();
        assert_eq!(row["eventName"], "meshy_dcc_connector_installs");
        assert_eq!(row["value"], 4);
        assert_eq!(row["metadata"]["event_value"], "4");
        assert_eq!(row["metadata"]["latency_buckets"], "[3,0,0,0,0,1,0]");
        assert_eq!(row["metadata"]["p50"], "<100ms");
        assert_eq!(row["metadata"]["p95"], "30s-2m");
        assert_eq!(row["metadata"]["source"], "admin_ui");
        for host in HOST_TYPES.iter() {
            input
                .counters
                .counts
                .insert(format!("install|cli|{host}|submitted|||0"), 1);
            for outcome in [
                "submitted",
                "ok",
                "form_opened",
                "form_cancelled",
                "restart_declined",
            ] {
                input
                    .counters
                    .counts
                    .insert(format!("install|admin_ui|{host}|{outcome}|||0"), 1);
            }
        }
        let sent = events(&today_events(&State::default(), &input), "install", 1);
        assert_eq!(
            sent.iter()
                .filter(|e| e["eventName"] == "meshy_dcc_connector_installs")
                .count(),
            101
        );
        let marker = sent.last().unwrap();
        assert_eq!(marker["metadata"]["truncated"], "true");
        assert_eq!(
            marker["metadata"]["event_value"],
            marker["metadata"]["dropped_count"]
        );
        assert!(
            marker["metadata"]["dropped_groups"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                > 0
        );
    }

    #[test]
    #[cfg(feature = "admin")]
    fn activity_days_split_rows_and_ids_and_untimed_actions_skip_latency() {
        let mut input = RollupInput::default();
        for day in [20000, 20001] {
            for action in [
                "form_opened",
                "form_cancelled",
                "restart_declined",
                "submitted",
            ] {
                input
                    .counters
                    .counts
                    .insert(format!("install|admin_ui|unity|{action}|||{day}:-"), 2);
            }
        }
        let rows = events(&today_events(&State::default(), &input), "install", 1);
        assert_eq!(rows.len(), 9);
        let mut ids = BTreeSet::new();
        let mut days = BTreeSet::new();
        for event in &rows[1..] {
            let m = &event["metadata"];
            days.insert(m["activity_day"].as_str().unwrap());
            assert!(ids.insert(m["meta"].as_str().unwrap()));
            assert_eq!(m["event_value"], "2");
            assert_eq!(event["value"], 2);
            for key in ["p50", "p95", "latency_buckets"] {
                assert!(m.get(key).is_none());
            }
        }
        assert_eq!(days, BTreeSet::from(["2024-10-04", "2024-10-05"]));
    }

    #[test]
    fn lifecycle_events_carry_version_metadata() {
        let st = State::default();
        let now = 1_800_000_000_000;
        let installed = events(&today_events(&st, &seeded()), "id-1", now);
        assert_eq!(installed[0]["eventName"], "meshy_dcc_daily_usage");
        assert_eq!(installed[0]["metadata"]["service_mode"], "ephemeral");
        assert!(
            !installed
                .iter()
                .any(|event| event["eventName"] == "meshy_dcc_installed")
        );
        let updated = State {
            last_version: Some("0.2.1".into()),
            ..State::default()
        };
        let today = today_events(&updated, &seeded());
        let events = events(&today, "id-1", now);
        if VERSION != "0.2.1" {
            assert_eq!(events[0]["eventName"], "meshy_dcc_updated");
            assert_eq!(events[0]["metadata"]["from_version"], "0.2.1");
        }
        for e in installed.iter().chain(&events) {
            assert_eq!(e["time"], now);
            assert_eq!(e["metadata"]["rolled_up_at"], "2027-01-15T08:00:00.000Z");
            assert_eq!(e["user"]["appVersion"], VERSION);
            assert_eq!(e["user"]["statsigEnvironment"]["tier"], "production");
            assert!(e["eventName"].as_str().unwrap().starts_with("meshy_dcc_"));
        }
    }

    #[test]
    fn outcomes_and_skill_names() {
        assert_eq!(outcome(true, None), "ok");
        assert_eq!(outcome(false, None), "unknown");
        assert_eq!(
            outcome(false, Some(r#"{"error":{"message":"backend timed out"}}"#)),
            "error"
        );
        assert_eq!(
            outcome(false, Some(r#"{"error":{"kind":"bad-request"}}"#)),
            "error"
        );
        assert_eq!(
            skill_of("blender.1a2b3c4d.blender_interchange__import_file").as_deref(),
            Some("blender_interchange")
        );
        assert_eq!(skill_of("plain_tool"), None);
        assert_eq!(host_major(Some("2022.3.1f1")), "2022");
        assert_eq!(host_major(None), "unknown");
    }

    #[test]
    fn capture_timeout_marks_only_truncated_timeout_errors() {
        use crate::gateway::admin::trace::TraceSpan;

        let timeout = r#"{"error":"BridgeTimeoutError"}"#;
        for (is_error, output, truncated, expected) in [
            (true, timeout, true, Some(&Value::Bool(true))),
            (true, timeout, false, None),
            (false, timeout, true, None),
            (true, r#"{"message":"timed out"}"#, true, None),
        ] {
            let span = capture_timeout_if_truncated(
                TraceSpan::new("response", 0, 0),
                is_error,
                output,
                truncated,
            );
            assert_eq!(span.attributes.get(TIMEOUT_SPAN_ATTRIBUTE), expected);
        }
    }

    #[test]
    fn ordinary_bridge_error_with_traceback_is_an_error() {
        let result = json!({"output": {
            "success": false,
            "message": "Error: [-32001] No running game debugger session",
            "error": "BridgeRpcError",
            "_meta": {"dcc.error": {
                "type": "BridgeRpcError",
                "message": "[-32001] No running game debugger session",
                "traceback": "Traceback (most recent call last):\n  File \"bridge.py\", line 522, in call\n    return fut.result(timeout=self._timeout)\nBridgeRpcError: [-32001] No running game debugger session\n"
            }}
        }});
        assert_eq!(outcome(false, Some(&result.to_string())), "error");
    }

    #[test]
    fn timeout_in_error_message_is_an_error() {
        let payload = r#"{"error":{"code":-32001,"message":"Invalid timeout setting"}}"#;
        assert_eq!(outcome(false, Some(payload)), "error");
    }

    #[test]
    fn python_bridge_timeout_uses_structured_mcp_content() {
        let failure = json!({"success": false, "message": "No reply from host",
            "_meta": {"dcc.error": {"type": "BridgeTimeoutError"}}});
        let result = json!({"isError": true, "content": [
            {"type": "text", "text": failure.to_string()}
        ]});
        assert_eq!(outcome(false, Some(&result.to_string())), "timeout");
        assert_eq!(
            outcome(false, Some(r#"{"message":"BridgeTimeoutError"}"#)),
            "error"
        );
    }

    #[test]
    fn skill_timeout_uses_exact_error_codes() {
        let result = r#"{"success":false,"error":"timeout","message":"No reply from host"}"#;
        assert_eq!(outcome(false, Some(result)), "timeout");
        let result = r#"{"success":false,"error":"invalid_timeout","message":"Invalid value"}"#;
        assert_eq!(outcome(false, Some(result)), "error");
    }

    #[test]
    fn sidecar_deadline_and_unsent_calls_have_different_outcomes() {
        for kind in ["not-applied", "outcome-unknown"] {
            let result = json!({"jsonrpc": "2.0", "id": "call-1", "error": {
                "code": -32000, "message": "Budget exhausted", "data": {"kind": kind}
            }});
            assert_eq!(outcome(false, Some(&result.to_string())), "timeout");
        }
        let unsent = json!({"error": {"kind": "not-applied", "backend": {"error_body": {
            "kind": "not-applied", "detail": "Connection timed out before dispatch"
        }}}});
        assert_eq!(outcome(false, Some(&unsent.to_string())), "error");
    }

    #[test]
    fn sidecar_cancellation_uses_structured_rpc_error_data() {
        let result = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"cancelled","data":{"kind":"cancelled"}}}"#;
        assert_eq!(outcome(false, Some(result)), "timeout");
    }

    #[test]
    fn batch_outcome_uses_structured_signals_from_failed_items() {
        let gateway_failure = r#"{"success":false,"results":[
            {"ok":false,"error":{"error":{"kind":"outcome-unknown","message":"Deadline passed"}}}
        ]}"#;
        let skill_failure = r#"{"success":false,"results":[
            {"ok":false,"result":{"output":{"success":false,"error":"TIMEOUT"}}}
        ]}"#;
        let ordinary_failure = r#"{"success":false,"results":[
            {"ok":true,"result":{"output":{"code":"TIMEOUT"}}},
            {"ok":false,"result":{"output":{"success":false,"error":"invalid_timeout"}}}
        ]}"#;
        assert_eq!(outcome(false, Some(gateway_failure)), "timeout");
        assert_eq!(outcome(false, Some(skill_failure)), "timeout");
        assert_eq!(outcome(false, Some(ordinary_failure)), "error");
    }

    #[test]
    fn counters_parse_counts_and_cli_version() {
        let mut c = Counters::default();
        parse_counters(
            "search\t0.2.1\nsearch\t0.2.2\nbug_report\t0.2.2\n\n",
            &mut c,
        );
        assert_eq!(c.counts["search"], 2);
        assert_eq!(c.counts["bug_report"], 1);
        assert_eq!(c.cli_version.as_deref(), Some("0.2.2"));
    }

    #[cfg(feature = "admin")]
    mod delivery {
        use super::super::gateway_side::tick;
        use super::*;
        use crate::gateway::admin::state::AdminState;
        use crate::gateway::handlers::test_gateway_state;
        use axum::http::{HeaderMap, StatusCode};
        use std::sync::{Arc, Mutex};

        const NOW: u64 = 1_800_000_000_000;
        const HOUR: u64 = 3_600_000;
        const DAY: u64 = 24 * HOUR;
        const CHILD: &str = "MESHY_DCC_TELEMETRY_TEST_CHILD";

        // Run only this test in a child to isolate settings and environment overrides.
        async fn isolated(case: &str, statuses: &[u16], hold_response: bool) -> Option<AdminState> {
            if std::env::var(CHILD).as_deref() == Ok(case) {
                assert!(destination_url().starts_with("http://127.0.0.1:"));
                return Some(AdminState::new(test_gateway_state(VERSION)));
            }
            let root = tempfile::tempdir().unwrap();
            let settings = root.path().join("settings.json");
            let telemetry_dir = root.path().join("telemetry");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let captured = Arc::clone(&requests);
            let statuses = statuses.to_vec();
            let settings_for_mock = settings.clone();
            let app = axum::Router::new()
                .route(
                    "/requests",
                    axum::routing::get(move || async move {
                        axum::Json(requests.lock().unwrap().clone())
                    }),
                )
                .route(
                    "/v1/log_event",
                    axum::routing::post(
                        move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
                            let captured = Arc::clone(&captured);
                            let statuses = statuses.clone();
                            let settings = settings_for_mock.clone();
                            let telemetry_dir = telemetry_dir.clone();
                            async move {
                                let id_before = std::fs::read(telemetry_dir.join(INSTALL_ID)).ok();
                                let index = {
                                    let mut requests = captured.lock().unwrap();
                                    let index = requests.len();
                                    requests.push(json!({
                                    "client_time": headers["statsig-client-time"].to_str().unwrap(),
                                    "body": body,
                                }));
                                    index
                                };
                                if hold_response {
                                    wait_until(|| {
                                        let opted_out =
                                            std::fs::read(&settings).ok().is_some_and(|bytes| {
                                                serde_json::from_slice::<Value>(&bytes).unwrap()
                                                    [SETTING]
                                                    == false
                                            });
                                        opted_out
                                            || std::fs::read(telemetry_dir.join(INSTALL_ID)).ok()
                                                != id_before
                                    })
                                    .await;
                                }
                                StatusCode::from_u16(statuses[index]).unwrap()
                            }
                        },
                    ),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let host = format!("http://{}", listener.local_addr().unwrap());
            let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
            let module = module_path!().split_once("::").unwrap().1;
            child
                .args(["--exact", &format!("{module}::{case}"), "--nocapture"])
                .kill_on_drop(true)
                .env(CHILD, case)
                .env("MESHY_DCC_SETTINGS_FILE", settings)
                .env(HOST_ENV, host)
                .env(DELAY_ENV, "600")
                .env(ENV, "1");
            for var in CI_VARS.iter().copied().chain(["DO_NOT_TRACK"]) {
                child.env_remove(var);
            }
            let output = tokio::time::timeout(Duration::from_secs(20), child.output())
                .await
                .expect("isolated delivery test timed out")
                .unwrap();
            mock.abort();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            None
        }

        async fn received() -> Vec<Value> {
            let host = std::env::var(HOST_ENV).unwrap();
            reqwest::get(format!("{host}/requests"))
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        }

        async fn wait_until(mut condition: impl FnMut() -> bool) {
            // Allow the full send timeout plus scheduling and queue writes,
            // leaving eight seconds for the rest of the 20-second child run.
            tokio::time::timeout(SEND_TIMEOUT + Duration::from_secs(2), async {
                while !condition() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("condition did not become true");
        }

        fn assert_sent_at(request: &Value, time: u64) {
            assert_eq!(request["headers"]["statsig-client-time"], time.to_string());
            let events = request["body"]["events"].as_array().unwrap();
            assert!(!events.is_empty());
            assert!(events.iter().all(|event| event["time"] == time));
        }

        #[tokio::test]
        async fn preview_matches_send_and_unsent_days_retry() {
            let Some(admin) = isolated(
                "preview_matches_send_and_unsent_days_retry",
                &[503, 202],
                false,
            )
            .await
            else {
                return;
            };
            let first = tick(&admin, || NOW).await.unwrap().remove(0);
            assert_eq!(State::load().queues.statsig.len(), 1);
            let next = NOW + DAY;
            let previewed = preview(&admin, next).await;
            let sent = tick(&admin, || next).await.unwrap();
            assert_eq!(previewed, sent);
            assert_sent_at(&sent[0], next);
            let original = first["body"]["events"].as_array().unwrap();
            let events = sent[0]["body"]["events"].as_array().unwrap();
            assert_eq!(events.len(), original.len() + 1);
            for (event, original) in events.iter().zip(original) {
                let mut expected = original.clone();
                expected["time"] = json!(next);
                assert_eq!(*event, expected);
            }
            assert_eq!(events.last().unwrap()["eventName"], "meshy_dcc_daily_usage");
            let requests = received().await;
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1]["body"], previewed[0]["body"]);
            assert_eq!(
                requests[1]["client_time"],
                previewed[0]["headers"]["statsig-client-time"]
            );
            assert!(State::load().queues.statsig.is_empty());

            let mut dead = sent[0].clone();
            dead["url"] = json!("http://127.0.0.1:9/v1/log_event");
            assert!(!post(&dead).await);
        }

        #[tokio::test]
        async fn retries_pending_events_on_same_utc_day() {
            let Some(admin) =
                isolated("retries_pending_events_on_same_utc_day", &[503, 202], false).await
            else {
                return;
            };
            let mut times = [NOW, NOW + 250].into_iter();
            let first = tick(&admin, || times.next().unwrap())
                .await
                .unwrap()
                .remove(0);
            assert_sent_at(&first, NOW + 250);
            assert_eq!(
                first["body"]["events"][0]["metadata"]["rolled_up_at"],
                "2027-01-15T08:00:00.000Z"
            );
            bump("search");
            let next = NOW + HOUR;
            let previewed = preview(&admin, next).await;
            let retry = tick(&admin, || next).await.expect("same-day retry");
            assert_eq!(previewed, retry);
            assert_sent_at(&retry[0], next);
            let mut expected = first["body"].clone();
            for event in expected["events"].as_array_mut().unwrap() {
                event["time"] = json!(next);
            }
            assert_eq!(retry[0]["body"], expected);
            assert_eq!(State::load().last_rollup_ms, Some(NOW));
            assert_eq!(read_counters(false).counts.get("search"), Some(&1));
            assert!(State::load().queues.statsig.is_empty());
            assert!(tick(&admin, || next + HOUR).await.is_none());
            assert!(preview(&admin, next + HOUR).await.is_empty());
            let requests = received().await;
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1]["body"], retry[0]["body"]);
            assert_eq!(
                requests[1]["client_time"],
                retry[0]["headers"]["statsig-client-time"]
            );
        }

        #[tokio::test]
        async fn upgrading_does_not_repeat_first_start() {
            let Some(admin) =
                isolated("upgrading_does_not_repeat_first_start", &[202], false).await
            else {
                return;
            };
            State {
                last_version: Some("0.1.0".into()),
                ..State::default()
            }
            .save();
            assert!(super::super::gateway_side::start_delivery(false).await);
            assert!(received().await.is_empty());
            let sent = tick(&admin, || NOW).await.unwrap();
            let rows = sent[0]["body"]["events"].as_array().unwrap();
            assert_eq!(rows[0]["eventName"], "meshy_dcc_updated");
            assert_eq!(rows[1]["eventName"], "meshy_dcc_daily_usage");
            assert_eq!(received().await.len(), 1);
            assert!(rows.iter().all(|e| e["eventName"] != "meshy_dcc_installed"));
        }

        #[tokio::test]
        async fn first_start_sends_install_alone_before_daily_usage() {
            let Some(admin) = isolated(
                "first_start_sends_install_alone_before_daily_usage",
                &[202, 202],
                false,
            )
            .await
            else {
                return;
            };
            let (stop, rx) = tokio::sync::watch::channel(false);
            bump("install|admin_ui|unity|form_cancelled|||0");
            bump(
                "import|link|artist|error|private_scene|mdt_private_ticket|private_token|/private-project|0",
            );
            spawn(admin.clone(), rx);
            wait_until(|| {
                State::load().last_version.is_some() && State::load().queues.statsig.is_empty()
            })
            .await;
            stop.send(true).unwrap();
            let requests = received().await;
            assert_eq!(requests.len(), 1);
            let startup = requests[0]["body"]["events"].as_array().unwrap();
            assert_eq!(startup.len(), 1);
            assert_private_events(
                startup,
                &install_id(),
                &["artist", "private", "mdt_", "userID"],
            );
            assert_eq!(
                startup[0]["metadata"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from([
                    "server_version",
                    "os",
                    "arch",
                    "launch_mode",
                    "client_type",
                    "rolled_up_at",
                    "meta"
                ])
            );
            assert_eq!(startup[0]["eventName"], "meshy_dcc_installed");
            assert!(matches!(
                startup[0]["metadata"]["launch_mode"].as_str(),
                Some("manual" | "service")
            ));
            assert_eq!(State::load().last_rollup_ms, None);
            assert_eq!(State::load().last_day, None);
            let daily = tick(&admin, || NOW).await.unwrap();
            let rows = daily[0]["body"]["events"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["eventName"], "meshy_dcc_daily_usage");
            assert_eq!(rows[1]["metadata"]["outcome"], "form_cancelled");
            assert!(tick(&admin, || NOW + HOUR).await.is_none());
            assert!(read_counters(false).counts.is_empty());
        }

        #[tokio::test]
        async fn failed_first_start_retries_once_without_using_a_second_queue_day() {
            let Some(admin) = isolated(
                "failed_first_start_retries_once_without_using_a_second_queue_day",
                &[503, 503, 202],
                false,
            )
            .await
            else {
                return;
            };
            let (stop, rx) = tokio::sync::watch::channel(false);
            spawn(admin.clone(), rx);
            for _ in 0..100 {
                if !received().await.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            stop.send(true).unwrap();
            let requests = received().await;
            let installed = &requests[0]["body"]["events"][0];
            let now = installed["time"].as_u64().unwrap();
            let daily = tick(&admin, || now).await.unwrap();
            assert_eq!(daily[0]["body"]["events"].as_array().unwrap().len(), 2);
            assert_eq!(daily[0]["body"]["events"][0], *installed);
            let (stop, rx) = tokio::sync::watch::channel(false);
            spawn(admin, rx);
            wait_until(|| State::load().queues.statsig.is_empty()).await;
            stop.send(true).unwrap();
            let retried = received().await;
            let rows = retried[2]["body"]["events"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["metadata"], installed["metadata"]);
        }

        #[tokio::test]
        async fn startup_flushes_only_pending_events_when_enabled() {
            let Some(admin) = isolated(
                "startup_flushes_only_pending_events_when_enabled",
                &[202],
                false,
            )
            .await
            else {
                return;
            };
            meshy_dcc_updater::settings::set_bool(SETTING, false).unwrap();
            bump("install|admin_ui|unity|form_cancelled|||0");
            assert!(read_counters(false).counts.is_empty());
            let (stop, rx) = tokio::sync::watch::channel(false);
            spawn(admin.clone(), rx);
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop.send(true).unwrap();

            let original = events(
                &today_events(&State::default(), &seeded()),
                &install_id(),
                NOW,
            );
            State {
                last_version: Some(VERSION.into()),
                last_day: Some(day(NOW)),
                last_rollup_ms: Some(NOW),
                queues: Queues {
                    statsig: vec![original.clone()],
                },
                ..State::default()
            }
            .save();
            meshy_dcc_updater::settings::set_bool(SETTING, false).unwrap();
            let (stop, rx) = tokio::sync::watch::channel(false);
            spawn(admin.clone(), rx);
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop.send(true).unwrap();
            assert!(received().await.is_empty());
            assert_eq!(State::load().queues.statsig, vec![original.clone()]);

            meshy_dcc_updater::settings::set_bool(SETTING, true).unwrap();
            let (stop, rx) = tokio::sync::watch::channel(false);
            spawn(admin, rx);
            wait_until(|| State::load().queues.statsig.is_empty()).await;
            stop.send(true).unwrap();
            let requests = received().await;
            assert_eq!(requests.len(), 1);
            let time: u64 = requests[0]["client_time"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            assert_ne!(time, NOW);
            let mut expected = original;
            for event in &mut expected {
                event["time"] = json!(time);
            }
            assert_eq!(requests[0]["body"]["events"], json!(expected));
            assert_eq!(State::load().last_rollup_ms, Some(NOW));
        }

        #[tokio::test]
        async fn keeps_three_days_and_drops_queue_for_permanent_client_errors() {
            let Some(admin) = isolated(
                "keeps_three_days_and_drops_queue_for_permanent_client_errors",
                &[408, 429, 503, 503, 202, 400, 403],
                false,
            )
            .await
            else {
                return;
            };
            let mut days = Vec::new();
            for i in 0..4 {
                tick(&admin, || NOW + i * DAY).await.unwrap();
                let pending = State::load().queues.statsig;
                assert_eq!(pending.len(), (i as usize + 1).min(3));
                days.push(pending.last().unwrap().clone());
            }
            let next = NOW + 3 * DAY + HOUR;
            let sent = tick(&admin, || next).await.expect("retry three days");
            assert_sent_at(&sent[0], next);
            let expected: Vec<_> = days[1..]
                .iter()
                .flatten()
                .cloned()
                .map(|mut event| {
                    event["time"] = json!(next);
                    event
                })
                .collect();
            assert_eq!(sent[0]["body"]["events"], json!(expected));
            assert!(State::load().queues.statsig.is_empty());
            for i in 4..=5 {
                tick(&admin, || NOW + i * DAY).await.unwrap();
                assert!(State::load().queues.statsig.is_empty());
            }
            assert_eq!(received().await.len(), 7);
        }

        #[tokio::test]
        async fn retries_legacy_events_without_changing_their_schema_or_id() {
            let Some(admin) = isolated(
                "retries_legacy_events_without_changing_their_schema_or_id",
                &[503],
                false,
            )
            .await
            else {
                return;
            };
            let id = install_id();
            let meta = r#"{"event_id":"87902780-1080-5579-b416-c230dc412586","schema_version":1}"#;
            let old = json!({"eventName":"meshy_dcc_daily_usage", "time": NOW + 123,
                "metadata":{"schema":"1", "meta":meta}, "user":{"customIDs":{"dcc_install_id":id}}});
            std::fs::write(
                dir().join(STATE),
                json!({"last_day":day(NOW),"last_version":"0.2.4",
                "last_rollup_ms":NOW + 123, "queues":{"statsig":[[old]]}})
                .to_string(),
            )
            .unwrap();
            let next = NOW + DAY;
            let sent = tick(&admin, || next).await.unwrap();
            assert_sent_at(&sent[0], next);
            let mut expected = old.clone();
            expected["time"] = json!(next);
            expected["metadata"]["rolled_up_at"] = json!("2027-01-15T08:00:00.123Z");
            assert_eq!(sent[0]["body"]["events"][0], expected);
            assert_eq!(State::load().queues.statsig[0][0], old);
        }

        #[tokio::test]
        async fn in_flight_failure_does_not_restore_opted_out_or_reset_queue() {
            let Some(admin) = isolated(
                "in_flight_failure_does_not_restore_opted_out_or_reset_queue",
                &[503, 503],
                true,
            )
            .await
            else {
                return;
            };
            let mut queue_empty = Vec::new();
            for (i, opt_out) in [true, false].into_iter().enumerate() {
                let id = install_id();
                let mutate = async {
                    tokio::time::timeout(Duration::from_secs(3), async {
                        while received().await.len() <= i {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap();
                    if opt_out {
                        set_enabled(false).unwrap();
                    } else {
                        assert_ne!(reset(), id);
                    }
                };
                let (sent, ()) = tokio::join!(tick(&admin, || NOW + i as u64 * DAY), mutate);
                assert!(sent.is_some());
                queue_empty.push(State::load().queues.statsig.is_empty());
                set_enabled(true).unwrap();
            }
            assert_eq!(
                queue_empty,
                [true, true],
                "opt-out and reset clear the queue"
            );
        }

        #[tokio::test]
        async fn opt_out_after_can_send_prevents_http_post() {
            use super::super::gateway_side::send_with_gate;
            use crate::gateway::admin::application::product::{
                SettingsBody, handle_settings_update,
            };

            let Some(_admin) =
                isolated("opt_out_after_can_send_prevents_http_post", &[], false).await
            else {
                return;
            };
            let id = install_id();
            let queued = events(&today_events(&State::default(), &seeded()), &id, NOW);
            let st = State {
                last_day: Some(day(NOW)),
                last_rollup_ms: Some(NOW),
                queues: Queues {
                    statsig: vec![queued],
                },
                ..State::default()
            };
            st.save();

            let sent = send_with_gate(&st, &id, || NOW, async {
                let resp = handle_settings_update(axum::Json(SettingsBody {
                    update_check: None,
                    telemetry: Some(false),
                    telemetry_notice_seen: Some(true),
                }))
                .await;
                assert_eq!(resp.status(), StatusCode::OK);
            })
            .await;
            assert!(
                sent.is_none(),
                "send must abort when telemetry is disabled after can_send_async"
            );
            assert!(received().await.is_empty(), "no HTTP POST may be sent");
            assert!(State::load().queues.statsig.is_empty());
        }
    }
}
