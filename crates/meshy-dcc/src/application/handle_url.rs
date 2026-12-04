//! `meshy-dcc://` custom URL scheme parser, CDN allowlist gate, and runtime
//! `gateway.json` discovery.

use std::collections::BTreeMap;
use std::path::Path;

use meshy_dcc_cloud::validate_meshy_cdn_url;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::domain::refusal::{Refusal, RefusalKind};

/// Allowed conflict policies for `import` requests.
pub const ALLOWED_CONFLICT_POLICIES: &[&str] = &["ask", "close_and_new", "import_resource"];

/// Parsed `meshy-dcc://` URI payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HandledUrl {
    Import(ImportUriPayload),
    Open(OpenUriPayload),
}

/// Validated `meshy-dcc://import?...` payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportUriPayload {
    pub version: u32,
    pub dcc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub animation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sim_ready: Option<bool>,
}

/// Validated `meshy-dcc://open?...` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenUriPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dcc: Option<String>,
}

/// Parse and strictly validate a `meshy-dcc://` URI.
///
/// Rejects:
/// - non-`meshy-dcc://` schemes (`http://`, `https://`, `javascript:`, etc.)
/// - unknown actions (anything other than `import` or `open`)
/// - non-allowlisted or non-HTTPS `url` query parameters
/// - unsupported `v` versions or invalid `conflict_policy`
pub fn parse_meshy_dcc_url(raw: &str) -> anyhow::Result<HandledUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_uri("empty_uri", "URI must not be empty"));
    }

    let parsed = Url::parse(trimmed)
        .map_err(|err| invalid_uri("malformed_uri", format!("invalid URI: {err}")))?;

    if parsed.scheme() != "meshy-dcc" {
        return Err(invalid_uri(
            "invalid_scheme",
            format!(
                "unsupported scheme '{}'; expected 'meshy-dcc'",
                parsed.scheme()
            ),
        ));
    }

    let action = parsed
        .host_str()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let params: BTreeMap<String, String> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    match action.as_str() {
        "import" => parse_import_params(&params).map(HandledUrl::Import),
        "open" => parse_open_params(&params).map(HandledUrl::Open),
        other => Err(invalid_uri(
            "unsupported_action",
            format!("unsupported meshy-dcc:// action '{other}'; expected 'import' or 'open'"),
        )),
    }
}

fn parse_import_params(params: &BTreeMap<String, String>) -> anyhow::Result<ImportUriPayload> {
    let version = match params.get("v").map(|s| s.trim()) {
        None | Some("") => 1,
        Some(raw) => raw
            .parse::<u32>()
            .map_err(|_| invalid_uri("invalid_version", format!("invalid v='{raw}'")))?,
    };
    if version != 1 {
        return Err(invalid_uri(
            "unsupported_version",
            format!("unsupported meshy-dcc://import version {version}; expected 1"),
        ));
    }

    let dcc = params
        .get("dcc")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid_uri("missing_dcc", "meshy-dcc://import requires 'dcc' parameter"))?;
    validate_identifier("dcc", &dcc)?;

    let url = match params
        .get("url")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(raw_url) => {
            let validated = validate_meshy_cdn_url(raw_url).map_err(|err| {
                invalid_uri("disallowed_url", format!("rejected import URL: {err}"))
            })?;
            Some(validated.to_string())
        }
        None => None,
    };

    let task_id = params
        .get("task_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref task_id) = task_id {
        validate_printable("task_id", task_id)?;
    }

    if url.is_none() && task_id.is_none() {
        return Err(invalid_uri(
            "missing_source",
            "meshy-dcc://import requires either 'url' or 'task_id'",
        ));
    }

    let format = params
        .get("format")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref fmt) = format
        && (fmt.len() > 16 || !fmt.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Err(invalid_uri(
            "invalid_parameter",
            "parameter 'format' must be an alphanumeric extension",
        ));
    }

    let conflict_policy = params
        .get("conflict_policy")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref policy) = conflict_policy
        && !ALLOWED_CONFLICT_POLICIES.contains(&policy.as_str())
    {
        return Err(invalid_uri(
            "invalid_conflict_policy",
            format!(
                "invalid conflict_policy '{policy}'; expected one of: {}",
                ALLOWED_CONFLICT_POLICIES.join(", ")
            ),
        ));
    }

    let animation = parse_optional_bool(params.get("animation"), "animation")?;
    let sim_ready = parse_optional_bool(params.get("sim_ready"), "sim_ready")?;
    let frame_rate = match params
        .get("frame_rate")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let parsed = raw.parse::<f64>().map_err(|_| {
                invalid_uri("invalid_frame_rate", format!("invalid frame_rate '{raw}'"))
            })?;
            if !parsed.is_finite() || parsed <= 0.0 || parsed > 240.0 {
                return Err(invalid_uri(
                    "invalid_frame_rate",
                    "frame_rate must be a finite number in (0, 240]",
                ));
            }
            Some(parsed)
        }
        None => None,
    };

    let request_id = params
        .get("request_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref request_id) = request_id {
        validate_printable("request_id", request_id)?;
    }
    let request_id = request_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let name = params
        .get("name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref name) = name
        && (name.len() > 128
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
            || name.contains('\0'))
    {
        return Err(invalid_uri(
            "invalid_name",
            "parameter 'name' must not contain path separators or traversal sequences",
        ));
    }
    let instance_id = params
        .get("instance_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Ok(ImportUriPayload {
        version,
        dcc: dcc.to_string(),
        format,
        url,
        name,
        task_id,
        request_id,
        instance_id,
        conflict_policy,
        animation,
        frame_rate,
        sim_ready,
    })
}

fn parse_open_params(params: &BTreeMap<String, String>) -> anyhow::Result<OpenUriPayload> {
    let tab = params
        .get("tab")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref tab) = tab {
        validate_slug("tab", tab)?;
    }

    let dcc = params
        .get("dcc")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref dcc) = dcc {
        validate_slug("dcc", dcc)?;
    }

    Ok(OpenUriPayload { tab, dcc })
}

fn validate_slug(field: &str, value: &str) -> anyhow::Result<()> {
    if value.len() > 64
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
    {
        return Err(invalid_uri(
            "invalid_parameter",
            format!("parameter '{field}' contains unsupported characters"),
        ));
    }
    Ok(())
}

/// The gateway's identifier rule: a letter or digit, then letters, digits,
/// `_` or `-`, at most 64 characters.
fn validate_identifier(field: &str, value: &str) -> anyhow::Result<()> {
    if !value
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
    {
        return Err(invalid_uri(
            "invalid_parameter",
            format!("parameter '{field}' must start with a letter or digit"),
        ));
    }
    validate_slug(field, value)
}

/// At most 128 characters, none of them control characters.
fn validate_printable(field: &str, value: &str) -> anyhow::Result<()> {
    if value.len() > 128 || value.chars().any(char::is_control) {
        return Err(invalid_uri(
            "invalid_parameter",
            format!("parameter '{field}' must be 1 to 128 printable characters"),
        ));
    }
    Ok(())
}

fn parse_optional_bool(raw: Option<&String>, field: &str) -> anyhow::Result<Option<bool>> {
    match raw.map(|s| s.trim().to_ascii_lowercase()) {
        None => Ok(None),
        Some(ref s) if s.is_empty() => Ok(None),
        Some(ref s) if matches!(s.as_str(), "1" | "true" | "yes") => Ok(Some(true)),
        Some(ref s) if matches!(s.as_str(), "0" | "false" | "no") => Ok(Some(false)),
        Some(other) => Err(invalid_uri(
            "invalid_boolean",
            format!("invalid boolean for '{field}': '{other}'"),
        )),
    }
}

fn invalid_uri(reason: &'static str, message: impl Into<String>) -> anyhow::Error {
    Refusal::new(RefusalKind::InvalidInput, reason, message).into()
}

/// Runtime gateway metadata read from `<data_dir>/gateway.json`.
#[derive(Debug, Clone, Deserialize)]
struct GatewayRuntimeFile {
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    pid: Option<u32>,
}

/// Discover the active local gateway loopback base URL from `<data_dir>/gateway.json`,
/// returning `None` if absent, invalid, non-loopback, or written by a process
/// that is no longer running (a gateway that crashed leaves its file behind).
#[must_use]
pub fn read_runtime_gateway_url(data_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(data_dir.join("gateway.json")).ok()?;
    let meta: GatewayRuntimeFile = serde_json::from_str(&raw).ok()?;
    let pid = meta.pid.filter(|pid| *pid != 0)?;
    if !meshy_dcc_gateway_ensure::is_process_alive(pid) {
        return None;
    }

    if let Some(port) = meta.port.filter(|p| *p != 0) {
        let host = meta
            .host
            .as_deref()
            .unwrap_or("127.0.0.1")
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']');
        if is_loopback_host(host) {
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.to_string()
            };
            return Some(format!("http://{host}:{port}"));
        }
    }

    for candidate in [meta.base_url, meta.url].into_iter().flatten() {
        if let Ok(parsed) = Url::parse(candidate.trim())
            && parsed.scheme() == "http"
            && let Some(host) = parsed.host_str()
            && is_loopback_host(host)
            && let Some(port) = parsed.port()
            && port != 0
        {
            return Some(format!("http://{host}:{port}"));
        }
    }

    None
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// [`read_runtime_gateway_url`], kept only when a Meshy DCC gateway answers
/// `/health` there. Another program may hold the port of a gateway that
/// stopped; it must not receive the link.
pub async fn discover_runtime_gateway_url(data_dir: &Path) -> Option<String> {
    let url = read_runtime_gateway_url(data_dir)?;
    gateway_answers_health(&url).await.then_some(url)
}

async fn gateway_answers_health(base_url: &str) -> bool {
    let Ok(http) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return false;
    };
    let Ok(resp) = http
        .get(format!("{}/health", base_url.trim_end_matches('/')))
        .send()
        .await
    else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    resp.json::<serde_json::Value>()
        .await
        .is_ok_and(|body| body["service"] == "meshy-dcc-gateway")
}

/// Build the local Admin UI URL for `meshy-dcc://open?tab=...&dcc=...`.
#[must_use]
pub fn build_open_admin_url(gateway_base_url: &str, open: &OpenUriPayload) -> String {
    let mut base = format!("{}/admin", gateway_base_url.trim_end_matches('/'));
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    let mut has_params = false;
    if let Some(ref tab) = open.tab {
        query.append_pair("tab", tab);
        has_params = true;
    }
    if let Some(ref dcc) = open.dcc {
        query.append_pair("dcc", dcc);
        has_params = true;
    }
    if has_params {
        base.push('?');
        base.push_str(&query.finish());
    }
    base
}

/// Build the local Admin UI URL that opens the confirmation card for a queued
/// `meshy-dcc://import` item.
#[must_use]
pub fn build_pending_import_admin_url(gateway_base_url: &str, pending_id: &str) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("panel", "home");
    query.append_pair("pending_import", pending_id);
    format!(
        "{}/admin?{}",
        gateway_base_url.trim_end_matches('/'),
        query.finish()
    )
}

/// Enqueue a validated `meshy-dcc://import` request into the local gateway's
/// pending confirmation queue so `meshy-dcc ui` can present a local confirmation card.
pub async fn enqueue_pending_import(
    gateway_base_url: &str,
    payload: &ImportUriPayload,
) -> anyhow::Result<String> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let endpoint = format!(
        "{}/admin/api/pending-imports",
        gateway_base_url.trim_end_matches('/')
    );
    let body = serde_json::json!({
        "request_id": payload.request_id,
        "dcc_type": payload.dcc,
        "format": payload.format,
        "url": payload.url,
        "task_id": payload.task_id,
        "name": payload.name,
        "instance_id": payload.instance_id,
        "conflict_policy": payload.conflict_policy,
        "animation": payload.animation,
        "frame_rate": payload.frame_rate,
        "sim_ready": payload.sim_ready,
    });
    let resp = http
        .post(&endpoint)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    let json: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
    if !status.is_success() {
        let message = json
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("gateway rejected pending import");
        // A gateway without the queue (404/405) leaves the caller another way
        // to confirm. Any other 4xx is the gateway refusing this link.
        if status.is_client_error()
            && status != reqwest::StatusCode::NOT_FOUND
            && status != reqwest::StatusCode::METHOD_NOT_ALLOWED
        {
            let code = json
                .get("code")
                .or_else(|| json.get("error"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("rejected");
            let (kind, reason) = match code {
                "import_not_enabled" => (RefusalKind::Conflict, "import_not_enabled"),
                _ => (RefusalKind::InvalidInput, "pending_import_rejected"),
            };
            return Err(Refusal::new(kind, reason, message.to_string())
                .with_details(serde_json::json!({
                    "http_status": status.as_u16(),
                    "code": code,
                }))
                .into());
        }
        anyhow::bail!(
            "gateway /admin/api/pending-imports returned HTTP {}: {message}",
            status.as_u16()
        );
    }
    json.pointer("/item/id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("gateway pending import response missing item.id"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_meshy_dcc_import_uri() {
        let uri = "meshy-dcc://import?v=1&dcc=substance3d_painter&format=glb&url=https%3A%2F%2Fassets.meshy.ai%2Fmodels%2Fabc%2Fhero.glb%3Fsig%3D1&name=Hero%20Asset&task_id=task-99&request_id=req-42&conflict_policy=ask";
        let parsed = parse_meshy_dcc_url(uri).expect("valid import URI");
        let HandledUrl::Import(payload) = parsed else {
            panic!("expected import payload");
        };
        assert_eq!(payload.version, 1);
        assert_eq!(payload.dcc, "substance3d_painter");
        assert_eq!(payload.format.as_deref(), Some("glb"));
        assert_eq!(
            payload.url.as_deref(),
            Some("https://assets.meshy.ai/models/abc/hero.glb?sig=1")
        );
        assert_eq!(payload.name.as_deref(), Some("Hero Asset"));
        assert_eq!(payload.task_id.as_deref(), Some("task-99"));
        assert_eq!(payload.request_id, "req-42");
        assert_eq!(payload.conflict_policy.as_deref(), Some("ask"));
    }

    #[test]
    fn parses_valid_meshy_dcc_open_uri() {
        let parsed = parse_meshy_dcc_url("meshy-dcc://open?tab=connectors&dcc=blender")
            .expect("valid open URI");
        assert_eq!(
            parsed,
            HandledUrl::Open(OpenUriPayload {
                tab: Some("connectors".to_string()),
                dcc: Some("blender".to_string()),
            })
        );
    }

    #[test]
    fn rejects_evil_non_cdn_and_disallowed_scheme_uris() {
        let cases = [
            // Evil non-CDN host inside import url
            "meshy-dcc://import?v=1&dcc=blender&format=glb&url=https%3A%2F%2Fevil.example%2Fpayload.glb",
            // Lookalike subdomain
            "meshy-dcc://import?v=1&dcc=blender&format=glb&url=https%3A%2F%2Fassets.meshy.ai.evil.example%2Fpayload.glb",
            // Plain HTTP CDN URL
            "meshy-dcc://import?v=1&dcc=blender&format=glb&url=http%3A%2F%2Fassets.meshy.ai%2Fmodel.glb",
            // javascript: inside url parameter
            "meshy-dcc://import?v=1&dcc=blender&format=glb&url=javascript%3Aalert(1)",
            // Top-level http:// instead of meshy-dcc://
            "http://assets.meshy.ai/model.glb",
            // Top-level javascript:
            "javascript:alert(1)",
            // Missing both url and task_id
            "meshy-dcc://import?v=1&dcc=blender&format=glb",
            // Unsupported version
            "meshy-dcc://import?v=2&dcc=blender&format=glb&url=https%3A%2F%2Fassets.meshy.ai%2Fmodel.glb",
            // Invalid conflict policy
            "meshy-dcc://import?v=1&dcc=blender&format=glb&url=https%3A%2F%2Fassets.meshy.ai%2Fmodel.glb&conflict_policy=overwrite_all",
        ];

        for bad in cases {
            assert!(
                parse_meshy_dcc_url(bad).is_err(),
                "expected URI to be rejected: {bad}"
            );
        }
    }

    #[test]
    fn link_parameters_follow_the_gateway_rules() {
        let base = "meshy-dcc://import?v=1&format=glb&url=https%3A%2F%2Fassets.meshy.ai%2Fm.glb";
        for (extra, reason) in [
            ("&dcc=blender&name=..%2Fevil", "invalid_name"),
            ("&dcc=blender&name=a%5Cb", "invalid_name"),
            ("&dcc=_blender", "invalid_parameter"),
            ("&dcc=blender&frame_rate=300", "invalid_frame_rate"),
            ("&dcc=blender&request_id=a%01b", "invalid_parameter"),
        ] {
            let err = parse_meshy_dcc_url(&format!("{base}{extra}"))
                .expect_err(&format!("expected {extra} to be rejected"));
            let refusal = err.downcast_ref::<Refusal>().expect("a refusal");
            assert_eq!(refusal.reason, reason, "{extra}");
        }
        let long_task = "x".repeat(129);
        assert!(
            parse_meshy_dcc_url(&format!(
                "meshy-dcc://import?v=1&dcc=blender&format=glb&task_id={long_task}"
            ))
            .is_err()
        );
        assert!(
            parse_meshy_dcc_url(
                "meshy-dcc://import?v=1&dcc=blender&format=gl-b&url=https%3A%2F%2Fassets.meshy.ai%2Fm.glb"
            )
            .is_err()
        );
        // The gateway lowercases the app; so does the link.
        let HandledUrl::Import(payload) =
            parse_meshy_dcc_url(&format!("{base}&dcc=Blender")).expect("valid link")
        else {
            panic!("expected import payload");
        };
        assert_eq!(payload.dcc, "blender");
    }

    #[test]
    fn reads_bracketed_ipv6_gateway_json() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        std::fs::write(
            dir.path().join("gateway.json"),
            format!(r#"{{"host":"::1","port":29765,"pid":{pid}}}"#),
        )
        .unwrap();
        assert_eq!(
            read_runtime_gateway_url(dir.path()).as_deref(),
            Some("http://[::1]:29765")
        );
    }

    #[test]
    fn ignores_gateway_json_left_by_a_stopped_gateway() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "true" })
            .args(if cfg!(windows) {
                &["/C", "exit"][..]
            } else {
                &[][..]
            })
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        std::fs::write(
            dir.path().join("gateway.json"),
            format!(r#"{{"host":"127.0.0.1","port":29765,"pid":{dead_pid}}}"#),
        )
        .unwrap();
        assert_eq!(read_runtime_gateway_url(dir.path()), None);

        // No pid at all: not written by a gateway of this version.
        std::fs::write(
            dir.path().join("gateway.json"),
            r#"{"host":"127.0.0.1","port":29765}"#,
        )
        .unwrap();
        assert_eq!(read_runtime_gateway_url(dir.path()), None);
    }

    #[tokio::test]
    async fn uses_gateway_json_only_when_a_gateway_answers_there() {
        use axum::routing::get;
        use axum::{Json, Router};

        async fn serve(app: Router) -> (u16, tokio::task::JoinHandle<()>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            (port, server)
        }
        let write = |dir: &Path, port: u16| {
            let pid = std::process::id();
            std::fs::write(
                dir.join("gateway.json"),
                format!(r#"{{"host":"127.0.0.1","port":{port},"pid":{pid}}}"#),
            )
            .unwrap();
        };
        let dir = tempfile::tempdir().unwrap();

        let (port, gateway) = serve(Router::new().route(
            "/health",
            get(|| async { Json(serde_json::json!({"ok": true, "service": "meshy-dcc-gateway"})) }),
        ))
        .await;
        write(dir.path(), port);
        assert_eq!(
            discover_runtime_gateway_url(dir.path()).await,
            Some(format!("http://127.0.0.1:{port}"))
        );
        gateway.abort();

        // Another program on the old port.
        let (port, other) = serve(Router::new().route("/health", get(|| async { "ok" }))).await;
        write(dir.path(), port);
        assert_eq!(discover_runtime_gateway_url(dir.path()).await, None);
        other.abort();

        // Nothing listening any more.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        write(dir.path(), port);
        assert_eq!(discover_runtime_gateway_url(dir.path()).await, None);
    }

    #[tokio::test]
    async fn enqueue_reports_the_gateway_refusing_a_link() {
        use axum::http::StatusCode;
        use axum::routing::post;
        use axum::{Json, Router};

        let app = Router::new().route(
            "/admin/api/pending-imports",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": "invalid_name",
                        "message": "name must not contain path separators or traversal sequences",
                    })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let HandledUrl::Import(payload) = parse_meshy_dcc_url(
            "meshy-dcc://import?v=1&dcc=blender&format=glb&url=https%3A%2F%2Fassets.meshy.ai%2Fm.glb",
        )
        .unwrap() else {
            panic!("expected import payload");
        };
        let err = enqueue_pending_import(&format!("http://{addr}"), &payload)
            .await
            .expect_err("a 400 is a refusal");
        let refusal = err.downcast_ref::<Refusal>().expect("a refusal");
        assert_eq!(refusal.reason, "pending_import_rejected");
        assert_eq!(refusal.details.as_ref().unwrap()["code"], "invalid_name");
        server.abort();
    }

    #[test]
    fn reads_loopback_gateway_json_and_rejects_remote_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        std::fs::write(
            dir.path().join("gateway.json"),
            format!(r#"{{"host":"127.0.0.1","port":29765,"pid":{pid}}}"#),
        )
        .unwrap();
        assert_eq!(
            read_runtime_gateway_url(dir.path()).as_deref(),
            Some("http://127.0.0.1:29765")
        );

        std::fs::write(
            dir.path().join("gateway.json"),
            format!(r#"{{"host":"evil.example","port":19765,"pid":{pid}}}"#),
        )
        .unwrap();
        assert_eq!(read_runtime_gateway_url(dir.path()), None);
    }

    #[test]
    fn builds_pending_import_admin_url_safely() {
        let url = build_pending_import_admin_url("http://127.0.0.1:19765/", "pend-123");
        assert_eq!(
            url,
            "http://127.0.0.1:19765/admin?panel=home&pending_import=pend-123"
        );
    }

    #[tokio::test]
    async fn enqueue_pending_import_posts_payload_to_gateway() {
        use axum::http::StatusCode;
        use axum::routing::post;
        use axum::{Json, Router};

        let app = Router::new().route(
            "/admin/api/pending-imports",
            post(|Json(body): Json<serde_json::Value>| async move {
                assert_eq!(body["dcc_type"], "blender");
                assert_eq!(body["format"], "glb");
                assert_eq!(body["name"], "Sci-Fi Crate");
                (
                    StatusCode::CREATED,
                    Json(serde_json::json!({
                        "ok": true,
                        "item": {
                            "id": "pending-abc-123",
                            "request_id": body["request_id"],
                        }
                    })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let parsed = parse_meshy_dcc_url(
            "meshy-dcc://import?v=1&dcc=blender&format=glb&url=https%3A%2F%2Fassets.meshy.ai%2Fmodels%2F1%2Fcrate.glb&name=Sci-Fi%20Crate&request_id=req-55",
        )
        .unwrap();
        let HandledUrl::Import(payload) = parsed else {
            panic!("expected import payload");
        };

        let pending_id = enqueue_pending_import(&format!("http://{addr}"), &payload)
            .await
            .unwrap();
        assert_eq!(pending_id, "pending-abc-123");
        server.abort();
    }
}
