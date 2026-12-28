//! Shared bug report assembly, redaction, preview, and intake submission for
//! both `meshy-dcc report` and `POST /admin/api/report`.
//!
//! Nothing here starts a gateway or a host: environment inspection and
//! registry reads are strictly read-only.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use meshy_dcc_lifecycle::application::{install, local_instance, local_registry};
use meshy_dcc_lifecycle::domain::refusal::{Refusal, RefusalKind};
use serde_json::{Map, Value, json};

use crate::redaction::{project_public_doctor, sanitize_public_prose, sanitize_public_text};
use crate::update::{CLI_BINARY_NAME, CLI_VERSION};

pub const REPORT_SCHEMA: &str = "meshy-dcc.report.v1";
/// The Meshy report intake (`scripts/reports/intake.py`); `MESHY_DCC_REPORT_URL` overrides it.
pub const REPORT_INTAKE_URL: &str =
    "https://6beiswtbomgzf5jzot2kgws5ti0hwrcc.lambda-url.us-west-2.on.aws/";
pub const REPORT_URL_ENV: &str = "MESHY_DCC_REPORT_URL";
pub const MAX_SUMMARY_CHARS: usize = 4000;
const ISSUES_URL: &str = "https://github.com/meshy-dev/meshy-dcc-core/issues?q=label%3Auser-report";
const MAX_REPORT_BYTES: usize = 256 * 1024;
const MAX_FINDINGS: usize = 20;
const MAX_FINDING_TEXT_CHARS: usize = 2000;
const SEND_TIMEOUT: Duration = Duration::from_secs(20);

/// Local gateway facts supplied when building a report snapshot in-process
/// inside the gateway.
#[derive(Debug, Clone)]
pub struct InProcessGatewayReportContext {
    pub registry_dir: PathBuf,
    pub own_port: u16,
    pub server_version: String,
}

/// Validate a user-supplied bug report summary.
pub fn validate_summary(summary: &str) -> anyhow::Result<()> {
    if summary.trim().is_empty()
        || summary.chars().count() > MAX_SUMMARY_CHARS
        || summary.contains('\0')
    {
        return Err(Refusal::new(
            RefusalKind::InvalidInput,
            "invalid_summary",
            format!("--summary must be 1 to {MAX_SUMMARY_CHARS} characters"),
        )
        .into());
    }
    Ok(())
}

/// The intake URL: the environment override, else the compiled-in one.
#[must_use]
pub fn intake_url() -> Option<String> {
    resolve_intake_url(
        &std::env::var(REPORT_URL_ENV).unwrap_or_default(),
        REPORT_INTAKE_URL,
    )
}

fn resolve_intake_url(from_env: &str, built_in: &str) -> Option<String> {
    let url = from_env.trim();
    let url = if url.is_empty() { built_in } else { url };
    (!url.is_empty()).then(|| url.to_string())
}

/// The CLI command that sends exactly what the preview shows.
#[must_use]
pub fn send_command(summary: &str, source: &str) -> Vec<String> {
    let mut command: Vec<String> = ["meshy-dcc", "report", "--summary", summary]
        .map(String::from)
        .into();
    if source != "cli" {
        command.extend(["--source".to_string(), source.to_string()]);
    }
    command.push("--yes".to_string());
    command
}

/// Whether a report outcome did not succeed (`failed` or `unknown`).
#[must_use]
pub fn did_not_send(value: &Value) -> bool {
    matches!(value["status"].as_str(), Some("failed" | "unknown"))
}

/// The report document. `findings` are newest first; the oldest are dropped
/// until the serialized payload fits the intake's size limit.
pub fn build_payload(
    summary: &str,
    source: &str,
    environment: Value,
    mut findings: Vec<Value>,
) -> anyhow::Result<Value> {
    findings.truncate(MAX_FINDINGS);
    loop {
        let payload = json!({
            "schema": REPORT_SCHEMA,
            "source": source,
            "summary": summary,
            "client": {
                "version": CLI_VERSION,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
            },
            "environment": environment,
            "findings": findings,
        });
        if serde_json::to_vec(&payload)?.len() <= MAX_REPORT_BYTES {
            return Ok(payload);
        }
        if findings.pop().is_none() {
            anyhow::bail!("the report exceeds {MAX_REPORT_BYTES} bytes without any findings");
        }
    }
}

/// What the user reviews before anything is sent.
pub fn preview(payload: &Value, send_command: Vec<String>) -> anyhow::Result<Value> {
    Ok(json!({
        "status": "preview",
        "bytes": serde_json::to_vec(payload)?.len(),
        "report": payload,
        "send_command": send_command,
    }))
}

/// POST the payload once. A timeout after the request went out is `unknown`:
/// the intake may have it, so the report is never resent.
pub async fn send(payload: &Value, url: Option<&str>) -> Value {
    let Some(url) = url else {
        return failed("report intake is not configured in this build");
    };
    let Ok(client) = reqwest::Client::builder()
        .timeout(SEND_TIMEOUT)
        .user_agent(format!("meshy-dcc/{CLI_VERSION}"))
        .build()
    else {
        return failed("could not start the report request");
    };
    let response = match client.post(url).json(payload).send().await {
        Ok(response) => response,
        Err(error) if error.is_connect() || error.is_builder() => {
            return failed("could not reach the report intake");
        }
        Err(_) => {
            return json!({
                "status": "unknown",
                "error": "the report intake did not answer; it may have received the report, so it was not resent",
            });
        }
    };
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        return json!({
            "status": "sent",
            "report_id": body["report_id"].as_str(),
            "issues_url": ISSUES_URL,
        });
    }
    let reason: String = body["error"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect();
    failed(
        format!(
            "the report intake refused it (HTTP {}) {reason}",
            status.as_u16()
        )
        .trim(),
    )
}

fn failed(error: impl Into<String>) -> Value {
    json!({"status": "failed", "error": error.into()})
}

/// Apply the public report environment projection to a `doctor`-shaped
/// snapshot: strip user labels, attach installed connectors and live
/// instances, and redact all private fields.
#[must_use]
pub fn sanitize_environment(mut snapshot: Value, registry_dir: Option<PathBuf>) -> Value {
    // Gateway profile names are the user's own labels, and these rows carry
    // window and project names; `instances` below replaces them.
    snapshot["profile"] = json!({"mode": snapshot.pointer("/profile/selected/mode")});
    if let Some(direct) = snapshot
        .pointer_mut("/local/inventory/direct_control")
        .and_then(Value::as_object_mut)
    {
        direct.remove("not_ready_instances");
    }
    if let Some(dead) = snapshot.pointer_mut("/local/inventory/dead")
        && let Some(rows) = dead.as_array()
    {
        *dead = Value::Array(
            rows.iter()
                .map(|row| {
                    json!({
                        "dcc_type": row.get("dcc_type").cloned().unwrap_or(Value::Null),
                        "status": row.get("status").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect(),
        );
    }
    // Which program holds the port is the user's business; that one does is not.
    if let Some(port_use) = snapshot.pointer_mut("/gateway/port_use")
        && !port_use.is_null()
    {
        *port_use = json!({"state": port_use["state"]});
    }
    snapshot["connectors"] = installed_connectors();
    snapshot["instances"] = registry_dir.map(live_instances).unwrap_or(Value::Null);
    project_public_doctor(&snapshot)
}

/// Build the public-safe environment snapshot directly inside the gateway
/// process, without spawning child processes or altering signal handlers.
///
/// Performs synchronous filesystem reads; invoke inside `spawn_blocking`.
#[must_use]
pub fn collect_in_process_environment(ctx: &InProcessGatewayReportContext) -> Value {
    let inventory = local_registry::inspect_local_instances(ctx.registry_dir.clone());
    let local_inventory = local_inventory_json(&ctx.registry_dir, &inventory);
    let snapshot = json!({
        "status": "ok",
        "cli": {
            "name": CLI_BINARY_NAME,
            "version": CLI_VERSION,
        },
        "profile": {
            "selected": {
                "mode": "local",
            },
        },
        "control": {
            "route": "gateway",
            "gateway_stats_recorded": true,
            "stats_hint": "Gateway-routed calls can be attributed with _meta.agent_context.session_id.",
        },
        "local": {
            "registry_dir": ctx.registry_dir,
            "inventory": local_inventory,
            "transition_registry": transition_registry_summary(&ctx.registry_dir),
        },
        "gateway": {
            "auto_start_enabled": false,
            "default_base_url": format!("http://127.0.0.1:{}", ctx.own_port),
            "status": {
                "host": "127.0.0.1",
                "port": ctx.own_port,
                "health_url": format!("http://127.0.0.1:{}/health", ctx.own_port),
                "healthy": true,
                "pid": std::process::id(),
                "alive": true,
                "running": true,
                "registry_dir": ctx.registry_dir,
                "cli_version": ctx.server_version,
            },
        },
        "server_binary": {
            "status": "ok",
            "source": "in_process",
            "version": ctx.server_version,
        },
    });
    sanitize_environment(snapshot, Some(ctx.registry_dir.clone()))
}

/// Format the read-only local registry inventory block shared by `doctor` and
/// in-process gateway reports.
#[must_use]
pub fn local_inventory_json(registry_dir: &Path, inventory: &anyhow::Result<Value>) -> Value {
    match inventory {
        Ok(value) => {
            let direct_control = direct_control_summary(value);
            json!({
                "ok": true,
                "source": value.get("source").cloned().unwrap_or(Value::Null),
                "total": value.get("total").cloned().unwrap_or(Value::Null),
                "read_only": true,
                "dead": value.get("dead").cloned().unwrap_or_else(|| json!([])),
                "registry_dir": value.get("registry_dir").cloned().unwrap_or_else(|| json!(registry_dir)),
                "direct_control": direct_control,
            })
        }
        Err(err) => json!({
            "ok": false,
            "registry_dir": registry_dir,
            "error": format!("{err:#}"),
        }),
    }
}

/// The registry read alongside `registry_dir` while connectors move off the
/// temp-dir registry, and how many live instances only it holds. `null` when
/// `registry_dir` was chosen explicitly.
#[must_use]
pub fn transition_registry_summary(registry_dir: &Path) -> Value {
    let Some(dir) = meshy_dcc_paths::transition_registry_dir(registry_dir) else {
        return Value::Null;
    };
    let instances = local_instance::transition_dcc_entries(registry_dir);
    let mut summary = json!({
        "registry_dir": dir,
        "read_only": true,
        "live_instances": instances.len(),
    });
    if !instances.is_empty() && dir == meshy_dcc_paths::legacy_registry_dir() {
        let dcc_types: BTreeSet<_> = instances
            .iter()
            .map(|entry| entry.dcc_type.as_str())
            .collect();
        summary["hint"] = json!(format!(
            "{} running instance(s) ({}) use an older Meshy DCC connector that registers in {}. \
             They stay visible for now; update the connector in those apps so they register in {}.",
            instances.len(),
            dcc_types.into_iter().collect::<Vec<_>>().join(", "),
            dir.display(),
            registry_dir.display(),
        ));
    }
    summary
}

/// Summarize direct-control readiness counts from a local registry inventory.
#[must_use]
pub fn direct_control_summary(inventory: &Value) -> Value {
    let Some(instances) = inventory.get("instances").and_then(Value::as_array) else {
        return json!({
            "ready": 0,
            "not_ready": 0,
            "reasons": {},
        });
    };

    let mut ready = 0_usize;
    let mut not_ready = 0_usize;
    let mut reasons = Map::new();
    let mut not_ready_instances = Vec::new();
    for instance in instances {
        let direct = instance.get("direct_control").unwrap_or(&Value::Null);
        if direct
            .get("ready")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            ready += 1;
            continue;
        }
        not_ready += 1;
        let reason = direct
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let current = reasons.get(reason).and_then(Value::as_u64).unwrap_or(0);
        reasons.insert(reason.to_string(), json!(current + 1));
        not_ready_instances.push(not_ready_instance_summary(instance, direct));
    }

    json!({
        "ready": ready,
        "not_ready": not_ready,
        "reasons": reasons,
        "not_ready_instances": not_ready_instances,
    })
}

fn not_ready_instance_summary(instance: &Value, direct: &Value) -> Value {
    json!({
        "dcc_type": instance.get("dcc_type").cloned().unwrap_or(Value::Null),
        "instance_id": instance.get("instance_id").cloned().unwrap_or(Value::Null),
        "instance_short": instance.get("instance_short").cloned().unwrap_or(Value::Null),
        "display_name": instance.get("display_name").cloned().unwrap_or(Value::Null),
        "mcp_url": instance.get("mcp_url").cloned().unwrap_or(Value::Null),
        "reason": direct.get("reason").cloned().unwrap_or(Value::Null),
        "service_status": direct.get("service_status").cloned().unwrap_or(Value::Null),
        "dispatch_status": direct.get("dispatch_status").cloned().unwrap_or(Value::Null),
        "role": direct.get("role").cloned().unwrap_or(Value::Null),
        "diagnostics": direct.get("diagnostics").cloned().unwrap_or(Value::Null),
        "recommended_next_action": direct
            .get("recommended_next_action")
            .cloned()
            .unwrap_or(Value::Null),
    })
}

/// Public summary of installed connectors from local install receipts.
#[must_use]
pub fn installed_connectors() -> Value {
    let connectors: BTreeSet<_> = install::receipt::list()
        .into_iter()
        .map(|receipt| (receipt.dcc_type, receipt.adapter_version))
        .collect();
    connectors
        .into_iter()
        .map(|(dcc_type, version)| json!({"dcc_type": dcc_type, "version": version}))
        .collect()
}

/// Public summary of live local instances (read-only snapshot; no eviction).
#[must_use]
pub fn live_instances(registry_dir: PathBuf) -> Value {
    let listing = local_registry::inspect_local_instances(registry_dir).unwrap_or(Value::Null);
    listing["instances"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            json!({
                "dcc_type": row["dcc_type"],
                "host_version": row["version"],
                "status": row["status"],
            })
        })
        .collect()
}

/// Project up to `MAX_FINDINGS` recent finding rows into public-safe form.
#[must_use]
pub fn project_findings(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .filter_map(project_finding)
        .take(MAX_FINDINGS)
        .collect()
}

/// The fields a reader needs, redacted and cut. Legacy feedback rows have no
/// `schema_version` and are not findings.
#[must_use]
pub fn project_finding(row: &Value) -> Option<Value> {
    row.get("schema_version")?;
    let mut finding = Map::new();
    for (key, value) in [
        ("recorded_at", row.get("recorded_at")),
        ("dcc_type", row.get("dcc_type")),
        ("adapter_version", row.get("adapter_version")),
        ("host_version", row.get("host_version")),
        ("phase", row.get("phase")),
        ("severity", row.get("severity")),
        ("tool_slug", row.get("tool_slug")),
        ("error_kind", row.pointer("/evidence/error_kind")),
        ("intent", row.get("intent")),
        ("observed", row.get("observed")),
        ("expected", row.get("expected")),
    ] {
        if let Some(text) = value.and_then(Value::as_str) {
            // Prose keeps its words; short fields such as a tool slug go whole.
            let text = if matches!(key, "intent" | "observed" | "expected") {
                sanitize_public_prose(text)
            } else {
                sanitize_public_text(text)
            };
            let text: String = text.chars().take(MAX_FINDING_TEXT_CHARS).collect();
            finding.insert(key.to_string(), Value::String(text));
        }
    }
    Some(Value::Object(finding))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::extract::{Json, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;

    use super::*;

    fn row(index: usize) -> Value {
        json!({
            "id": format!("feedback-{index}"),
            "timestamp": 1787536800.0 + index as f64,
            "recorded_at": format!("2026-10-27T03:15:{index:02}.000Z"),
            "schema_version": 1,
            "fingerprint": format!("sha256:{}", "a".repeat(64)),
            "dcc_type": "maya",
            "adapter": "meshy-dcc-maya",
            "adapter_version": "0.3.0",
            "core_version": "0.2.0",
            "host_version": "2026.1",
            "os": "macos",
            "phase": "dispatch",
            "severity": "blocker",
            "tool_slug": "maya.create_sphere",
            "intent": "Make a sphere",
            "observed": "x".repeat(5000),
            "expected": "A sphere",
            "repro": {"argv": ["meshy-dcc", "status"], "steps": []},
            "evidence": {"error_kind": "tool_failed", "instance_id": "private-instance"},
            "redaction_status": {"mode": "public-safe"},
        })
    }

    #[test]
    fn findings_keep_only_public_fields_cut_and_redacted() {
        let mut private = row(1);
        private["intent"] = json!("Open /home/artist/rig.ma");
        let finding = project_finding(&private).unwrap();
        let keys: Vec<_> = finding.as_object().unwrap().keys().cloned().collect();

        assert_eq!(
            keys.iter().map(String::as_str).collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "recorded_at",
                "dcc_type",
                "adapter_version",
                "host_version",
                "phase",
                "severity",
                "tool_slug",
                "error_kind",
                "intent",
                "observed",
                "expected",
            ])
        );
        assert_eq!(finding["error_kind"], "tool_failed");
        assert_eq!(finding["intent"], "Open [path]");
        assert_eq!(finding["observed"].as_str().unwrap().chars().count(), 2000);
        assert!(!finding.to_string().contains("private-instance"));
        // A legacy feedback row is not a finding.
        assert!(project_finding(&json!({"id": "x", "blocker": "y"})).is_none());
    }

    #[test]
    fn payload_drops_the_oldest_findings_to_fit_the_size_limit() {
        // Newest first; each finding is ~16 KiB, so 20 of them cannot fit.
        let findings: Vec<_> = (0..20)
            .map(|index| json!({"recorded_at": index, "observed": "x".repeat(16 * 1024)}))
            .collect();

        let payload = build_payload("it broke", "cli", json!({}), findings).unwrap();
        let kept = payload["findings"].as_array().unwrap();

        assert!(serde_json::to_vec(&payload).unwrap().len() <= MAX_REPORT_BYTES);
        assert!((1..20).contains(&kept.len()));
        // The newest survive, in order.
        assert_eq!(kept[0]["recorded_at"], 0);
        assert_eq!(kept.last().unwrap()["recorded_at"], kept.len() - 1);
        assert_eq!(payload["schema"], REPORT_SCHEMA);
        assert_eq!(payload["client"]["version"], CLI_VERSION);
    }

    #[test]
    fn live_instances_name_only_the_app_its_version_and_its_status() {
        use meshy_dcc_transport::discovery::file_registry::FileRegistry;
        use meshy_dcc_transport::discovery::types::ServiceEntry;

        let dir = tempfile::tempdir().unwrap();
        let registry = FileRegistry::new(dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", 18080);
        entry.display_name = Some("Maya-Rig".into());
        entry.version = Some("2026.1".into());
        registry.register(entry).unwrap();

        assert_eq!(
            live_instances(dir.path().to_path_buf()),
            json!([{"dcc_type": "maya", "host_version": "2026.1", "status": "available"}])
        );
    }

    #[tokio::test]
    async fn sending_without_an_intake_url_fails_without_a_request() {
        let payload = build_payload("it broke", "cli", json!({}), Vec::new()).unwrap();

        assert_eq!(
            send(&payload, None).await,
            json!({"status": "failed", "error": "report intake is not configured in this build"})
        );
    }

    #[tokio::test]
    async fn send_posts_the_payload_and_returns_the_intake_report_id() {
        type Seen = Arc<Mutex<Vec<(String, Value)>>>;
        async fn intake(
            State(seen): State<Seen>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> (StatusCode, Json<Value>) {
            let agent = headers["user-agent"].to_str().unwrap().to_string();
            seen.lock().unwrap().push((agent, body));
            (
                StatusCode::ACCEPTED,
                Json(json!({"report_id": "20261027T031500Z-1a2b3c4d"})),
            )
        }

        let seen = Seen::default();
        let app = Router::new()
            .route("/report", post(intake))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let payload = build_payload("it broke", "ui", json!({}), Vec::new()).unwrap();

        let result = send(&payload, Some(&format!("http://{addr}/report"))).await;

        assert_eq!(result["status"], "sent");
        assert_eq!(result["report_id"], "20261027T031500Z-1a2b3c4d");
        assert_eq!(result["issues_url"], ISSUES_URL);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, format!("meshy-dcc/{CLI_VERSION}"));
        assert_eq!(seen[0].1, payload);
        server.abort();
    }

    #[test]
    fn the_environment_overrides_the_built_in_intake_url() {
        assert_eq!(resolve_intake_url("", ""), None);
        assert_eq!(resolve_intake_url("  ", ""), None);
        assert_eq!(
            resolve_intake_url("", "https://b/r").as_deref(),
            Some("https://b/r")
        );
        assert_eq!(
            resolve_intake_url(" http://e/r ", "https://b/r").as_deref(),
            Some("http://e/r")
        );
    }

    #[test]
    fn summaries_are_one_to_four_thousand_characters() {
        assert!(validate_summary("it broke").is_ok());
        assert!(validate_summary(&"x".repeat(MAX_SUMMARY_CHARS)).is_ok());
        assert!(validate_summary("  ").is_err());
        assert!(validate_summary("bad\0nul").is_err());
        assert!(validate_summary(&"x".repeat(MAX_SUMMARY_CHARS + 1)).is_err());
    }

    #[test]
    fn in_process_environment_redacts_paths_and_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let launches = dir.path().join("start-instance");
        std::fs::create_dir(&launches).unwrap();
        std::fs::write(
            launches.join("private-launch.json"),
            json!({"project":"/private/SecretIsland", "recovery":{"operation_id":"private-launch"}}).to_string(),
        ).unwrap();
        let env = collect_in_process_environment(&InProcessGatewayReportContext {
            registry_dir: dir.path().to_path_buf(),
            own_port: 19765,
            server_version: CLI_VERSION.into(),
        });
        assert!(!env.to_string().contains("private-launch"));
        assert!(!env.to_string().contains("SecretIsland"));
        assert_eq!(env["status"], "ok");
        assert_eq!(env["profile"]["mode"], "local");
        assert_eq!(env["local"]["registry_dir"], "[path-redacted]");
        assert_eq!(env["gateway"]["default_base_url"], "[url-redacted]");
        assert_eq!(env["gateway"]["status"]["host"], "[endpoint-redacted]");
        assert_eq!(env["gateway"]["status"]["port"], "[endpoint-redacted]");
        assert_eq!(env["gateway"]["status"]["pid"], "[id-redacted]");
        assert!(env["connectors"].is_array());
        assert!(env["instances"].is_array());
    }

    #[test]
    fn a_report_says_the_port_is_taken_but_not_by_what() {
        let snapshot = json!({"gateway": {"port_use": {
            "state": "other_program",
            "holders": [{"pid": 7, "name": "secret-tool"}],
            "message": "Port 19765 is in use by secret-tool (process 7)",
        }}});
        let env = sanitize_environment(snapshot, None);
        assert_eq!(
            env["gateway"]["port_use"],
            json!({"state": "other_program"})
        );
    }

    #[test]
    fn dead_connectors_do_not_expose_names_or_short_identifiers_in_reports() {
        use meshy_dcc_transport::discovery::file_registry::FileRegistry;
        use meshy_dcc_transport::discovery::types::ServiceEntry;
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let registry = FileRegistry::new(dir.path()).unwrap();
        let mut dead = ServiceEntry::new("maya", "127.0.0.1", 18080);
        dead.display_name = Some("ClientSecretProject-HeroRig".into());
        dead.pid = Some(999_999);
        dead.host_pid = Some(999_998);
        dead.last_heartbeat = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        let dead_id = dead.instance_id.to_string();
        let dead_short: String = dead
            .instance_id
            .simple()
            .to_string()
            .chars()
            .take(8)
            .collect();
        registry.register(dead).unwrap();

        // In-process gateway environment path:
        let in_process = collect_in_process_environment(&InProcessGatewayReportContext {
            registry_dir: dir.path().to_path_buf(),
            own_port: 19765,
            server_version: CLI_VERSION.into(),
        });
        assert_eq!(
            in_process["local"]["inventory"]["dead"],
            json!([{"dcc_type": "maya", "status": "available"}])
        );
        let serialized_gateway = in_process.to_string();
        assert!(!serialized_gateway.contains("ClientSecretProject-HeroRig"));
        assert!(!serialized_gateway.contains(&dead_short));
        assert!(!serialized_gateway.contains(&dead_id));

        // CLI doctor -> sanitize_environment path:
        let inventory = local_registry::inspect_local_instances(dir.path().to_path_buf());
        let cli_snapshot = json!({
            "profile": { "selected": { "mode": "local" } },
            "local": {
                "registry_dir": dir.path(),
                "inventory": local_inventory_json(dir.path(), &inventory),
            },
        });
        let sanitized_cli = sanitize_environment(cli_snapshot, Some(dir.path().to_path_buf()));
        assert_eq!(
            sanitized_cli["local"]["inventory"]["dead"],
            json!([{"dcc_type": "maya", "status": "available"}])
        );
        let serialized_cli = sanitized_cli.to_string();
        assert!(!serialized_cli.contains("ClientSecretProject-HeroRig"));
        assert!(!serialized_cli.contains(&dead_short));
        assert!(!serialized_cli.contains(&dead_id));

        // Defense-in-depth in project_public_doctor for any remaining objects:
        let projected = project_public_doctor(&json!({
            "display_name": "ClientSecretProject-HeroRig",
            "instance_short": dead_short,
        }));
        assert_eq!(projected["display_name"], "[id-redacted]");
        assert_eq!(projected["instance_short"], "[id-redacted]");
    }
}
