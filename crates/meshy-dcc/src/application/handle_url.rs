//! `meshy-dcc://` custom URL scheme parser, CDN allowlist gate, and runtime
//! `gateway.json` discovery.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

#[cfg(feature = "meshy-cloud")]
pub use meshy_dcc_cloud::Region;
use meshy_dcc_models::import_params::{
    MAX_IDENTIFIER_LEN, is_import_ticket, is_printable_text, is_safe_name, is_slug_chars,
};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::domain::refusal::{Refusal, RefusalKind};

/// Lightweight region marker when compiled without `meshy-cloud`.
#[cfg(not(feature = "meshy-cloud"))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Region {
    #[default]
    Global,
    Cn,
}

#[cfg(not(feature = "meshy-cloud"))]
impl Region {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Cn => "cn",
        }
    }

    #[must_use]
    pub fn parse_exact(raw: &str) -> Option<Self> {
        match raw {
            "global" => Some(Self::Global),
            "cn" => Some(Self::Cn),
            _ => None,
        }
    }
}

/// Default runtime data directory (`$MESHY_DCC_DATA_DIR`, else `~/.meshy-dcc`)
/// where `gateway.json` is written.
pub fn default_runtime_data_dir() -> PathBuf {
    if let Some(override_dir) = std::env::var_os("MESHY_DCC_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(override_dir);
    }
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".meshy-dcc")
}

/// Parsed `meshy-dcc://` URI payload.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HandledUrl {
    Import(ImportUriPayload),
    Open(OpenUriPayload),
}

/// Validated `meshy-dcc://import?v=2&...` payload.
///
/// `ticket` is the website's import ticket for the model. It is a secret: it
/// is never serialized, and the custom [`fmt::Debug`] implementation redacts
/// it. A link names no format: Meshy picks one when the ticket is redeemed.
#[derive(Clone, PartialEq, Serialize)]
pub struct ImportUriPayload {
    pub version: u32,
    pub dcc: String,
    #[serde(skip)]
    pub ticket: String,
    /// The Meshy region of the website that sent the link.
    pub region: Region,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Dedupes the confirmation queue. Each confirmed import is a new request
    /// with its own ID.
    pub request_id: String,
}

impl fmt::Debug for ImportUriPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportUriPayload")
            .field("version", &self.version)
            .field("dcc", &self.dcc)
            .field("ticket", &"<redacted>")
            .field("region", &self.region)
            .field("name", &self.name)
            .field("request_id", &self.request_id)
            .finish()
    }
}

/// Validated `meshy-dcc://open?...` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenUriPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dcc: Option<String>,
    /// `quiet=1`: start the service and open nothing.
    #[serde(default)]
    pub quiet: bool,
}

/// Parse and strictly validate a `meshy-dcc://` URI.
///
/// Rejects:
/// - non-`meshy-dcc://` schemes (`http://`, `https://`, `javascript:`, etc.)
/// - unknown actions (anything other than `import` or `open`)
/// - import links that are not `v=2`, carry a `url`, or lack a valid
///   `ticket` or `region`
///
/// No refusal repeats the ticket.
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
        "import" => {
            let result = parse_import_params(&params);
            #[cfg(feature = "webapp-import")]
            if result.is_err() {
                link_refusal(params.get("dcc").map_or("", String::as_str), "invalid_link");
            }
            result.map(HandledUrl::Import)
        }
        "open" => parse_open_params(&params).map(HandledUrl::Open),
        other => Err(invalid_uri(
            "unsupported_action",
            format!("unsupported meshy-dcc:// action '{other}'; expected 'import' or 'open'"),
        )),
    }
}

#[cfg(feature = "webapp-import")]
pub(crate) fn link_refusal(dcc: &str, reason: &str) {
    use meshy_dcc_gateway::import::{ImportEvent, notify_local};
    notify_local(ImportEvent::LinkRefused { dcc, reason });
}

fn parse_import_params(params: &BTreeMap<String, String>) -> anyhow::Result<ImportUriPayload> {
    // Links from before the ticket (`v=1`, or no `v`) carried a signed
    // download URL or a task ID; neither is accepted any more.
    match params.get("v").map(|s| s.trim()) {
        Some("2") => {}
        None | Some("") => {
            return Err(invalid_uri(
                "missing_version",
                "meshy-dcc://import requires v=2; send the model again from the Meshy website",
            ));
        }
        Some(_) => {
            return Err(invalid_uri(
                "unsupported_version",
                "unsupported meshy-dcc://import version; expected v=2",
            ));
        }
    }
    if params.contains_key("url") {
        return Err(invalid_uri(
            "url_not_allowed",
            "meshy-dcc://import takes a ticket, not a 'url'; send the model again from the Meshy website",
        ));
    }

    let dcc = params
        .get("dcc")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid_uri("missing_dcc", "meshy-dcc://import requires 'dcc' parameter"))?;
    validate_identifier("dcc", &dcc)?;

    let ticket = match params.get("ticket").map(String::as_str) {
        None | Some("") => {
            return Err(invalid_uri(
                "missing_ticket",
                "meshy-dcc://import requires 'ticket' parameter",
            ));
        }
        Some(ticket) if is_import_ticket(ticket) => ticket.to_string(),
        Some(_) => {
            return Err(invalid_uri(
                "invalid_ticket",
                "parameter 'ticket' is not a Meshy import ticket",
            ));
        }
    };

    let region = match params.get("region").map(String::as_str) {
        None | Some("") => {
            return Err(invalid_uri(
                "missing_region",
                "meshy-dcc://import requires 'region' parameter",
            ));
        }
        Some(raw) => Region::parse_exact(raw).ok_or_else(|| {
            invalid_uri(
                "invalid_region",
                "parameter 'region' must be 'global' or 'cn'",
            )
        })?,
    };

    // Other parameters are ignored: later optional parameters need no new
    // `v`. That includes what earlier links carried: `format` (Meshy picks
    // the format when the ticket is redeemed), `conflict_policy`,
    // `animation` and `instance_id` (the confirmation card chooses), and the
    // retired `task_id`, `frame_rate` and `sim_ready`.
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
        && !is_safe_name(name)
    {
        return Err(invalid_uri(
            "invalid_name",
            "parameter 'name' must not contain path separators or traversal sequences",
        ));
    }

    Ok(ImportUriPayload {
        version: 2,
        dcc,
        ticket,
        region,
        name,
        request_id,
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

    let quiet = params
        .get("quiet")
        .is_some_and(|value| matches!(value.trim(), "1" | "true"));

    Ok(OpenUriPayload { tab, dcc, quiet })
}

fn validate_slug(field: &str, value: &str) -> anyhow::Result<()> {
    if !is_slug_chars(value, MAX_IDENTIFIER_LEN) {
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
    if !is_printable_text(value) {
        return Err(invalid_uri(
            "invalid_parameter",
            format!("parameter '{field}' must be 1 to 128 printable characters"),
        ));
    }
    Ok(())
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
    let Ok(http) = meshy_dcc_gateway_ensure::local_client_builder()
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
    resp.bytes()
        .await
        .is_ok_and(|body| meshy_dcc_gateway_ensure::identity::is_gateway_health(&body))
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
///
/// The ticket goes only to the gateway on this computer, never through a
/// proxy.
pub async fn enqueue_pending_import(
    gateway_base_url: &str,
    payload: &ImportUriPayload,
) -> anyhow::Result<String> {
    let http = meshy_dcc_gateway_ensure::local_client_builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let endpoint = format!(
        "{}/admin/api/pending-imports",
        gateway_base_url.trim_end_matches('/')
    );
    let body = serde_json::json!({
        "request_id": payload.request_id,
        "dcc_type": payload.dcc,
        "ticket": payload.ticket,
        "region": payload.region,
        "name": payload.name,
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

    /// `mdt_` and 43 base64url characters.
    const TICKET: &str = "mdt_0123456789abcdefghijklmnopqrstuvwxyzABCDEFG";

    fn link(extra: &str) -> String {
        format!("meshy-dcc://import?v=2&dcc=blender&ticket={TICKET}&region=global{extra}")
    }

    fn import_payload(raw: &str) -> ImportUriPayload {
        match parse_meshy_dcc_url(raw).expect("a valid import link") {
            HandledUrl::Import(payload) => payload,
            other => panic!("expected an import link, got {other:?}"),
        }
    }

    fn refusal_reason(raw: &str) -> String {
        let err = parse_meshy_dcc_url(raw).expect_err(&format!("expected {raw} to be refused"));
        let refusal = err.downcast_ref::<Refusal>().expect("a refusal");
        let shown = format!("{err} {err:?} {:?}", refusal.details);
        assert!(
            !shown.contains(&TICKET[4..]),
            "the refusal repeats the ticket: {shown}"
        );
        refusal.reason.to_string()
    }

    #[test]
    fn parses_a_ticket_link() {
        let payload = import_payload(&format!(
            "meshy-dcc://import?v=2&dcc=substance3d_painter&ticket={TICKET}&region=cn&name=Hero%20Asset&request_id=req-42"
        ));
        assert_eq!(payload.version, 2);
        assert_eq!(payload.dcc, "substance3d_painter");
        assert_eq!(payload.ticket, TICKET);
        assert_eq!(payload.region, Region::Cn);
        assert_eq!(payload.name.as_deref(), Some("Hero Asset"));
        assert_eq!(payload.request_id, "req-42");

        // Without a request ID the link gets one, for the confirmation queue.
        assert!(!import_payload(&link("")).request_id.is_empty());
    }

    #[test]
    fn the_ticket_is_never_printed_or_serialized() {
        let payload = import_payload(&link("&name=Crate"));
        let debug = format!("{payload:?} {:?}", HandledUrl::Import(payload.clone()));
        assert!(!debug.contains(&TICKET[4..]), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
        let body = serde_json::to_string(&HandledUrl::Import(payload)).unwrap();
        assert!(!body.contains(&TICKET[4..]), "{body}");
        assert!(!body.contains("ticket"), "{body}");
        assert!(body.contains(r#""region":"global""#), "{body}");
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
                quiet: false,
            })
        );
        for (link, quiet) in [
            ("meshy-dcc://open", false),
            ("meshy-dcc://open?quiet=1", true),
            ("meshy-dcc://open?quiet=0", false),
        ] {
            let HandledUrl::Open(open) = parse_meshy_dcc_url(link).unwrap() else {
                panic!("{link}");
            };
            assert_eq!(open.quiet, quiet, "{link}");
        }
    }

    #[test]
    fn refuses_links_that_are_not_v2_ticket_links() {
        let cdn = "https%3A%2F%2Fassets.meshy.ai%2Fmodel.glb";
        for (raw, reason) in [
            // The links of earlier versions.
            (
                format!("meshy-dcc://import?v=1&dcc=blender&format=glb&url={cdn}"),
                "unsupported_version",
            ),
            (
                "meshy-dcc://import?v=1&dcc=blender&format=glb&task_id=task-1".to_string(),
                "unsupported_version",
            ),
            (
                format!("meshy-dcc://import?dcc=blender&format=glb&url={cdn}"),
                "missing_version",
            ),
            (
                format!("meshy-dcc://import?v=&dcc=blender&ticket={TICKET}&region=global"),
                "missing_version",
            ),
            (
                format!("meshy-dcc://import?dcc=blender&ticket={TICKET}&region=global"),
                "missing_version",
            ),
            (
                format!("meshy-dcc://import?v=1&dcc=blender&ticket={TICKET}&region=global"),
                "unsupported_version",
            ),
            (
                format!(
                    "meshy-dcc://import?v=1&dcc=blender&ticket={TICKET}&region=global&format=glb"
                ),
                "unsupported_version",
            ),
            (
                format!("meshy-dcc://import?v=3&dcc=blender&ticket={TICKET}&region=global"),
                "unsupported_version",
            ),
            // A v2 link never carries a download URL, even next to a ticket.
            (link(&format!("&url={cdn}")), "url_not_allowed"),
            (link("&url="), "url_not_allowed"),
            // The ticket.
            (
                "meshy-dcc://import?v=2&dcc=blender&region=global".to_string(),
                "missing_ticket",
            ),
            (
                "meshy-dcc://import?v=2&dcc=blender&ticket=&region=global".to_string(),
                "missing_ticket",
            ),
            (
                format!(
                    "meshy-dcc://import?v=2&dcc=blender&ticket={}&region=global",
                    &TICKET[..46]
                ),
                "invalid_ticket",
            ),
            (
                format!("meshy-dcc://import?v=2&dcc=blender&ticket={TICKET}x&region=global"),
                "invalid_ticket",
            ),
            (
                format!(
                    "meshy-dcc://import?v=2&dcc=blender&ticket=msy_{}&region=global",
                    &TICKET[4..]
                ),
                "invalid_ticket",
            ),
            (
                format!("meshy-dcc://import?v=2&dcc=blender&ticket=%20{TICKET}&region=global"),
                "invalid_ticket",
            ),
            // The region.
            (
                format!("meshy-dcc://import?v=2&dcc=blender&ticket={TICKET}"),
                "missing_region",
            ),
            (
                format!("meshy-dcc://import?v=2&dcc=blender&ticket={TICKET}&format=glb"),
                "missing_region",
            ),
            (
                format!("meshy-dcc://import?v=2&dcc=blender&ticket={TICKET}&region=Global"),
                "invalid_region",
            ),
            (
                format!("meshy-dcc://import?v=2&dcc=blender&ticket={TICKET}&region=eu"),
                "invalid_region",
            ),
            // The rest.
            (
                format!("meshy-dcc://import?v=2&ticket={TICKET}&region=global"),
                "missing_dcc",
            ),
        ] {
            assert_eq!(refusal_reason(&raw), reason, "{raw}");
        }

        for bad in [
            "http://assets.meshy.ai/model.glb",
            "javascript:alert(1)",
            "meshy-dcc://export?v=2",
        ] {
            assert!(parse_meshy_dcc_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn other_import_parameters_are_ignored() {
        let payload = import_payload(&link("&task_id=task-1&frame_rate=300&sim_ready=x&later=1"));
        let body = serde_json::to_value(&payload).unwrap();
        for key in ["task_id", "frame_rate", "sim_ready", "later"] {
            assert!(body.get(key).is_none(), "{key}: {body}");
        }
    }

    /// A link names no format: Meshy picks it when the ticket is redeemed.
    /// The parameters earlier links carried (`format`, `conflict_policy`,
    /// `animation`, `instance_id`) are ignored, whatever their values.
    #[test]
    fn a_link_needs_no_format_and_its_earlier_parameters_are_ignored() {
        let bare = format!("meshy-dcc://import?v=2&dcc=blender&ticket={TICKET}&region=global");
        let payload = import_payload(&bare);
        assert_eq!(payload.dcc, "blender");
        assert_eq!(payload.region, Region::Global);

        for extra in [
            "&format=glb&conflict_policy=close_and_new&animation=true&instance_id=inst-1234",
            "&format=zip&conflict_policy=overwrite_all&animation=maybe&instance_id=",
            "&format=&conflict_policy=&animation=",
        ] {
            let with_extra = import_payload(&format!("{bare}{extra}"));
            assert_eq!(with_extra.dcc, payload.dcc, "{extra}");
            assert_eq!(with_extra.ticket, payload.ticket, "{extra}");
            let body = serde_json::to_value(&with_extra).unwrap();
            for key in ["format", "conflict_policy", "animation", "instance_id"] {
                assert!(body.get(key).is_none(), "{key}: {body}");
            }
        }
    }

    #[test]
    fn link_parameters_follow_the_gateway_rules() {
        for (extra, reason) in [
            ("&name=..%2Fevil", "invalid_name"),
            ("&name=a%5Cb", "invalid_name"),
            ("&request_id=a%01b", "invalid_parameter"),
        ] {
            assert_eq!(refusal_reason(&link(extra)), reason, "{extra}");
        }
        assert_eq!(
            refusal_reason(&format!(
                "meshy-dcc://import?v=2&dcc=_blender&ticket={TICKET}&region=global"
            )),
            "invalid_parameter"
        );
        // The gateway lowercases the app; so does the link.
        let payload = import_payload(&format!(
            "meshy-dcc://import?v=2&dcc=Blender&ticket={TICKET}&region=global"
        ));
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
        let payload = import_payload(&link(""));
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
                assert_eq!(body["name"], "Sci-Fi Crate");
                assert_eq!(body["ticket"], TICKET);
                assert_eq!(body["region"], "global");
                assert_eq!(body["request_id"], "req-55");
                // Only the link's own parameters: an earlier link's format,
                // conflict policy, target and animation stay behind.
                for key in [
                    "url",
                    "task_id",
                    "format",
                    "conflict_policy",
                    "instance_id",
                    "animation",
                ] {
                    assert!(body.get(key).is_none(), "{key}: {body}");
                }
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

        let payload = import_payload(&link(
            "&name=Sci-Fi%20Crate&request_id=req-55&format=glb&conflict_policy=ask&instance_id=inst-1234&animation=true",
        ));

        let pending_id = enqueue_pending_import(&format!("http://{addr}"), &payload)
            .await
            .unwrap();
        assert_eq!(pending_id, "pending-abc-123");
        server.abort();
    }
}
