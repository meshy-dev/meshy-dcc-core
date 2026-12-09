//! Region endpoint profiles, Meshy CDN allowlist validation, and DCC consumer mapping.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::CloudError;

/// Environment override for the Hosted MCP resource endpoint (primarily for testing).
pub const ENV_MCP_URL: &str = "MESHY_DCC_MCP_URL";
/// Environment override for the OAuth 2.1 issuer base URL (primarily for testing).
pub const ENV_OAUTH_ISSUER: &str = "MESHY_DCC_OAUTH_ISSUER";
/// Environment override for the full import ticket redeem endpoint, which is
/// otherwise the issuer's. Read once when the gateway starts; see [`RedeemUrl`].
pub const ENV_REDEEM_URL: &str = "MESHY_DCC_REDEEM_URL";
/// Path of the import ticket redeem endpoint, under the issuer or on the
/// [`ENV_REDEEM_URL`] host.
pub const REDEEM_PATH: &str = "/openapi/dcc/v1/import-tickets/redeem";
/// Environment variable adding exact HTTPS asset hostnames (comma-separated, no wildcards).
pub const ENV_ALLOWED_ASSET_HOSTS: &str = "MESHY_DCC_ALLOWED_ASSET_HOSTS";
/// Environment override for the region's Meshy website origin, whose
/// `/oauth/authorize` page signs the user in (an HTTPS origin, or a loopback
/// `http://` origin for tests).
pub const ENV_WEB_ORIGIN: &str = "MESHY_DCC_WEB_ORIGIN";

/// Exact Meshy CDN hostnames permitted for signed asset downloads.
pub const CDN_ALLOWED_HOSTS: &[&str] = &[
    "assets.meshy.ai",
    "cdn.meshy.ai",
    "assets.meshy.cn",
    "cdn.meshy.cn",
];

/// Supported Meshy cloud regions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Region {
    #[default]
    Global,
    Cn,
}

impl Region {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Cn => "cn",
        }
    }

    /// Exactly `global` or `cn`: no other spelling, case or alias.
    #[must_use]
    pub fn parse_exact(raw: &str) -> Option<Self> {
        match raw {
            "global" => Some(Self::Global),
            "cn" => Some(Self::Cn),
            _ => None,
        }
    }
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Region {
    type Err = CloudError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global" | "us" | "intl" => Ok(Self::Global),
            "cn" | "china" => Ok(Self::Cn),
            other => Err(CloudError::InvalidRegion(other.to_string())),
        }
    }
}

/// Concrete cloud endpoint profile for a region, with optional env overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudProfile {
    pub region: Region,
    pub mcp_resource: String,
    pub oauth_issuer: String,
    pub web_origin: String,
}

impl CloudProfile {
    /// Default production endpoints for `region`.
    #[must_use]
    pub fn for_region(region: Region) -> Self {
        match region {
            Region::Global => Self {
                region,
                mcp_resource: "https://mcp.meshy.ai/mcp".to_string(),
                oauth_issuer: "https://api.meshy.ai".to_string(),
                web_origin: "https://www.meshy.ai".to_string(),
            },
            Region::Cn => Self {
                region,
                mcp_resource: "https://mcp.meshy.cn/mcp".to_string(),
                oauth_issuer: "https://api.meshy.cn".to_string(),
                web_origin: "https://meshy.cn".to_string(),
            },
        }
    }

    /// Resolve a profile for `region`, applying the `MESHY_DCC_MCP_URL`,
    /// `MESHY_DCC_OAUTH_ISSUER` and `MESHY_DCC_WEB_ORIGIN` overrides when set.
    /// An issuer or web origin that is not HTTPS (or loopback) is ignored.
    #[must_use]
    pub fn from_env(region: Region) -> Self {
        let mut profile = Self::for_region(region);
        if let Ok(mcp_url) = std::env::var(ENV_MCP_URL) {
            let trimmed = mcp_url.trim();
            if !trimmed.is_empty() {
                profile.mcp_resource = trimmed.to_string();
            }
        }
        if let Some(issuer) = std::env::var(ENV_OAUTH_ISSUER)
            .ok()
            .and_then(|raw| issuer_from(&raw))
        {
            profile.oauth_issuer = issuer;
        }
        if let Some(origin) = std::env::var(ENV_WEB_ORIGIN)
            .ok()
            .and_then(|raw| web_origin_from(&raw))
        {
            profile.web_origin = origin;
        }
        profile
    }

    /// The region's sign-in page on its website.
    #[must_use]
    pub fn authorize_page(&self) -> String {
        format!("{}/oauth/authorize", self.web_origin.trim_end_matches('/'))
    }
}

/// Whether `raw` is a URL on this machine (`localhost`, `127.0.0.0/8` or
/// `::1`), whatever its scheme. Such endpoints are only ever test servers.
#[must_use]
pub fn is_loopback_url(raw: &str) -> bool {
    is_loopback_host(Url::parse(raw.trim()).ok().as_ref().and_then(Url::host))
}

fn is_loopback_host(host: Option<url::Host<&str>>) -> bool {
    match host {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Whether `label` is a DNS label: 1 to 63 lowercase letters, digits or
/// hyphens, without a hyphen at either end.
fn is_dns_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `domain` is a subdomain of `meshy.ai` or `meshy.cn` spelled in
/// plain DNS labels: no punycode (`xn--`), which only lookalike letters
/// would need.
fn is_meshy_subdomain(domain: &str) -> bool {
    let Some(prefix) = domain
        .strip_suffix(".meshy.ai")
        .or_else(|| domain.strip_suffix(".meshy.cn"))
    else {
        return false;
    };
    domain.len() <= 253
        && prefix
            .split('.')
            .all(|label| is_dns_label(label) && !label.starts_with("xn--"))
}

/// `raw` as an OAuth issuer: an HTTPS URL, or plain HTTP on this computer for
/// tests, without userinfo, query or fragment. The trailing `/` is dropped.
#[must_use]
pub fn issuer_from(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let allowed = match parsed.scheme() {
        "https" => parsed.host().is_some(),
        "http" => is_loopback_url(trimmed),
        _ => false,
    };
    allowed.then(|| trimmed.to_string())
}

/// An import ticket redeem endpoint other than the issuer's
/// ([`ENV_REDEEM_URL`]): HTTPS on a subdomain of `meshy.ai` or `meshy.cn`, or a
/// test server on this computer, at [`REDEEM_PATH`], without userinfo, query,
/// fragment or port 0. The redeem sends the `meshy-dcc` access token there,
/// hence the host rule.
///
/// `Debug` shows the host only.
#[derive(Clone, PartialEq, Eq)]
pub struct RedeemUrl(Url);

impl RedeemUrl {
    /// `raw` as a redeem endpoint, when it is an allowed one.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::allowed(Url::parse(raw.trim()).ok()?)
    }

    fn allowed(url: Url) -> Option<Self> {
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.port() == Some(0)
            || url.path() != REDEEM_PATH
        {
            return None;
        }
        let loopback = is_loopback_host(url.host());
        let allowed = match url.scheme() {
            "https" => {
                loopback
                    || matches!(url.host(), Some(url::Host::Domain(domain))
                        if is_meshy_subdomain(domain))
            }
            "http" => loopback,
            _ => false,
        };
        allowed.then_some(Self(url))
    }

    /// The endpoint [`ENV_REDEEM_URL`] names, if it is an allowed one.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        Self::from_setting(std::env::var(ENV_REDEEM_URL).ok().as_deref())
    }

    /// The endpoint a [`ENV_REDEEM_URL`] value names. Logs the host it is
    /// used for, or that it is ignored, never the value itself.
    pub(crate) fn from_setting(raw: Option<&str>) -> Option<Self> {
        let raw = raw.map(str::trim).filter(|raw| !raw.is_empty())?;
        let Ok(url) = Url::parse(raw) else {
            tracing::warn!(
                "{ENV_REDEEM_URL} is not a URL and is ignored; \
                 import tickets are redeemed at the issuer"
            );
            return None;
        };
        let host = url.host_str().unwrap_or_default().to_string();
        let allowed = Self::allowed(url);
        match &allowed {
            Some(_) => tracing::info!(
                host = host.as_str(),
                "{ENV_REDEEM_URL} is set: import tickets are redeemed at this host"
            ),
            None => tracing::warn!(
                host = host.as_str(),
                "{ENV_REDEEM_URL} is ignored: not the HTTPS redeem endpoint of a Meshy host; \
                 import tickets are redeemed at the issuer"
            ),
        }
        allowed
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// The host, the most of the address a log shows.
    #[must_use]
    pub fn host(&self) -> &str {
        self.0.host_str().unwrap_or_default()
    }
}

impl fmt::Debug for RedeemUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RedeemUrl").field(&self.host()).finish()
    }
}

/// `raw` as a website origin (`scheme://host[:port]`): HTTPS, or plain HTTP
/// on `127.0.0.1` or `localhost` for tests. No path, query, fragment or
/// userinfo.
#[must_use]
pub fn web_origin_from(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(parsed.path(), "" | "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let allowed = match parsed.scheme() {
        "https" => matches!(parsed.host(), Some(url::Host::Domain(_))),
        "http" => match parsed.host() {
            Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            _ => false,
        },
        _ => false,
    };
    allowed.then(|| parsed.origin().ascii_serialization())
}

/// Validate that `raw` is a strict HTTPS URL pointing to an allowlisted Meshy CDN host.
///
/// Rejects `http://`, `javascript:`, `file:`, credentials in userinfo,
/// non-default ports, and any host not in [`CDN_ALLOWED_HOSTS`].
pub fn validate_meshy_cdn_url(raw: &str) -> Result<Url, CloudError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CloudError::InvalidUrl {
            url: raw.to_string(),
            reason: "URL must not be empty".to_string(),
        });
    }

    let parsed = Url::parse(trimmed).map_err(|err| CloudError::InvalidUrl {
        url: raw.to_string(),
        reason: err.to_string(),
    })?;

    if parsed.scheme() != "https" {
        return Err(CloudError::DisallowedCdnUrl(format!(
            "scheme '{}' is not permitted; only https is allowed",
            parsed.scheme()
        )));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CloudError::DisallowedCdnUrl(
            "URL userinfo is not permitted".to_string(),
        ));
    }

    if let Some(port) = parsed.port()
        && port != 443
    {
        return Err(CloudError::DisallowedCdnUrl(format!(
            "non-standard port {port} is not permitted"
        )));
    }

    let Some(host) = parsed.host_str() else {
        return Err(CloudError::DisallowedCdnUrl(
            "URL must include a hostname".to_string(),
        ));
    };

    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
    let extra_allowed = std::env::var(ENV_ALLOWED_ASSET_HOSTS)
        .ok()
        .is_some_and(|raw| extra_asset_hosts(&raw).contains(&host_lower));
    if !CDN_ALLOWED_HOSTS.contains(&host_lower.as_str()) && !extra_allowed {
        return Err(CloudError::DisallowedCdnUrl(host_lower));
    }

    Ok(parsed)
}

/// Exact hostnames from a comma-separated [`ENV_ALLOWED_ASSET_HOSTS`] value:
/// lowercase DNS names only, no wildcards, ports, paths, userinfo or IP
/// literals. The one parser for both asset URL checks.
pub(crate) fn extra_asset_hosts(raw: &str) -> Vec<String> {
    raw.split(',')
        .filter_map(normalize_exact_asset_host)
        .collect()
}

fn normalize_exact_asset_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.len() > 253
        || trimmed.contains('*')
        || trimmed.contains('/')
        || trimmed.contains(':')
        || trimmed.contains('@')
        || trimmed.contains(char::is_whitespace)
        || !trimmed.contains('.')
        || trimmed.parse::<std::net::IpAddr>().is_ok()
    {
        return None;
    }
    trimmed.split('.').all(is_dns_label).then_some(trimmed)
}

/// Map a Core `dcc_type` identifier to the Hosted MCP `download_model` consumer tag.
#[must_use]
pub fn dcc_type_to_consumer(dcc_type: &str) -> String {
    let normalized = dcc_type.trim().to_ascii_lowercase().replace('-', "_");
    let suffix = match normalized.as_str() {
        "substance3d_painter" | "substance_painter" | "painter" => "painter",
        "3ds_max" | "3dsmax" | "max" => "max",
        "material_maker" | "materialmaker" => "material_maker",
        "roblox_studio" | "roblox" => "roblox",
        other => other,
    };
    format!("dcc:{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profiles_match_frozen_endpoints() {
        let global = CloudProfile::for_region(Region::Global);
        assert_eq!(global.mcp_resource, "https://mcp.meshy.ai/mcp");
        assert_eq!(global.oauth_issuer, "https://api.meshy.ai");
        assert_eq!(global.web_origin, "https://www.meshy.ai");

        let cn = CloudProfile::for_region(Region::Cn);
        assert_eq!(cn.mcp_resource, "https://mcp.meshy.cn/mcp");
        assert_eq!(cn.oauth_issuer, "https://api.meshy.cn");
        assert_eq!(cn.web_origin, "https://meshy.cn");
        assert_eq!(cn.authorize_page(), "https://meshy.cn/oauth/authorize");
    }

    #[test]
    fn regions_parse_only_their_exact_names() {
        assert_eq!(Region::parse_exact("global"), Some(Region::Global));
        assert_eq!(Region::parse_exact("cn"), Some(Region::Cn));
        for other in ["Global", "CN", " cn", "us", "intl", "china", ""] {
            assert_eq!(Region::parse_exact(other), None, "{other:?}");
        }
    }

    #[test]
    fn web_origin_overrides_accept_only_origins() {
        assert_eq!(
            web_origin_from("https://web.example.test/").as_deref(),
            Some("https://web.example.test")
        );
        assert_eq!(
            web_origin_from(" https://Web.Example.test:443 ").as_deref(),
            Some("https://web.example.test")
        );
        assert_eq!(
            web_origin_from("http://127.0.0.1:3700").as_deref(),
            Some("http://127.0.0.1:3700")
        );
        assert_eq!(
            web_origin_from("http://localhost:3700").as_deref(),
            Some("http://localhost:3700")
        );
        for rejected in [
            "http://web.example.test",
            "https://web.example.test/oauth",
            "https://web.example.test/?x=1",
            "https://user@web.example.test",
            "https://10.0.0.1",
            "http://192.168.1.2:3700",
            "ftp://meshy.ai",
            "not a url",
        ] {
            assert_eq!(web_origin_from(rejected), None, "{rejected}");
        }
    }

    #[test]
    fn issuer_overrides_are_https_or_loopback() {
        for (raw, issuer) in [
            ("https://api.example.test/", "https://api.example.test"),
            (
                " https://api.example.test/oauth ",
                "https://api.example.test/oauth",
            ),
            ("http://127.0.0.1:3700", "http://127.0.0.1:3700"),
            ("http://localhost:3700/", "http://localhost:3700"),
        ] {
            assert_eq!(issuer_from(raw).as_deref(), Some(issuer), "{raw}");
        }
        for rejected in [
            "",
            "http://api.example.test",
            "http://192.168.1.2:3700",
            "https://user@api.example.test",
            "https://api.example.test/?x=1",
            "https://api.example.test/#x",
            "ftp://api.example.test",
            "not a url",
        ] {
            assert_eq!(issuer_from(rejected), None, "{rejected}");
        }
    }

    /// A redeem endpoint receives the `meshy-dcc` token: only HTTPS on a
    /// Meshy subdomain, or a test server on this computer.
    #[test]
    fn redeem_urls_are_https_on_a_meshy_subdomain_or_loopback() {
        const PATH: &str = "/openapi/dcc/v1/import-tickets/redeem";
        // Labels of these lengths, joined by dots.
        let labels = |lengths: &[usize]| -> String {
            let labels: Vec<String> = lengths.iter().map(|n| "a".repeat(*n)).collect();
            labels.join(".")
        };
        for accepted in [
            format!("https://redeem.example.meshy.ai{PATH}"),
            format!(" https://REDEEM.Example.Meshy.AI{PATH} "),
            format!("https://api.meshy.cn{PATH}"),
            format!("https://redeem.example.meshy.ai:8443{PATH}"),
            format!("http://127.0.0.1:5005{PATH}"),
            format!("http://localhost:5005{PATH}"),
            format!("http://[::1]:5005{PATH}"),
            format!("https://127.0.0.1:5005{PATH}"),
            format!("https://a-1.b2.meshy.ai{PATH}"),
            format!("https://{}.meshy.ai{PATH}", "a".repeat(63)),
            // 253 bytes in all.
            format!("https://{}.meshy.ai{PATH}", labels(&[63, 63, 63, 52])),
        ] {
            let url = RedeemUrl::parse(&accepted).unwrap_or_else(|| panic!("{accepted}"));
            assert!(url.as_str().ends_with(PATH), "{accepted}");
        }
        assert_eq!(
            RedeemUrl::parse(&format!("https://REDEEM.Example.Meshy.AI{PATH}"))
                .unwrap()
                .host(),
            "redeem.example.meshy.ai"
        );
        for ignored in [
            String::new(),
            "not a url".to_string(),
            format!("http://redeem.example.meshy.ai{PATH}"),
            format!("http://192.168.1.2:5005{PATH}"),
            format!("https://example.com{PATH}"),
            format!("https://user:secret@redeem.example.meshy.ai{PATH}"),
            format!("https://user@redeem.example.meshy.ai{PATH}"),
            format!("https://meshy.ai.evil.com{PATH}"),
            format!("https://redeem.meshy.ai.evil.com{PATH}"),
            format!("https://evilmeshy.ai{PATH}"),
            format!("https://meshy.ai{PATH}"),
            format!("https://redeem.example.meshy.ai.{PATH}"),
            format!("https://redeem.example.meshy.ai{PATH}?token=1"),
            format!("https://redeem.example.meshy.ai{PATH}#x"),
            format!("https://10.0.0.1{PATH}"),
            format!("ftp://redeem.example.meshy.ai{PATH}"),
            // Not a subdomain made of DNS labels.
            format!("https://meshy.cn{PATH}"),
            format!("https://.meshy.ai{PATH}"),
            format!("https://..meshy.ai{PATH}"),
            format!("https://a..meshy.ai{PATH}"),
            format!("https://*.meshy.ai{PATH}"),
            format!("https://-a.meshy.ai{PATH}"),
            format!("https://a-.meshy.cn{PATH}"),
            format!("https://a_b.meshy.ai{PATH}"),
            format!("https://{}.meshy.ai{PATH}", "a".repeat(64)),
            // 254 bytes in all.
            format!("https://{}.meshy.ai{PATH}", labels(&[63, 63, 63, 53])),
            // Lookalike letters (a Cyrillic `е`) and their punycode.
            format!("https://evil.m\u{435}shy.ai{PATH}"),
            format!("https://r\u{435}deem.meshy.ai{PATH}"),
            format!("https://xn--rdeem-zwe.meshy.ai{PATH}"),
            // Port 0.
            format!("https://redeem.example.meshy.ai:0{PATH}"),
            format!("http://127.0.0.1:0{PATH}"),
            // The redeem path, exactly.
            "https://redeem.example.meshy.ai".to_string(),
            "https://redeem.example.meshy.ai/".to_string(),
            format!("https://redeem.example.meshy.ai{PATH}/"),
            "https://redeem.example.meshy.ai/openapi/dcc/v1/import-tickets".to_string(),
            format!("https://redeem.example.meshy.ai/v2{PATH}"),
            "http://127.0.0.1:5005/".to_string(),
        ] {
            assert_eq!(RedeemUrl::parse(&ignored), None, "{ignored}");
        }
    }

    /// The test server exception covers `localhost`, `127.0.0.0/8` and
    /// `::1` only.
    #[test]
    fn a_loopback_redeem_url_is_localhost_or_a_loopback_ip() {
        const PATH: &str = "/openapi/dcc/v1/import-tickets/redeem";
        for accepted in [
            format!("http://LOCALHOST:5005{PATH}"),
            format!("http://127.1.2.3:5005{PATH}"),
            format!("http://[0:0:0:0:0:0:0:1]:5005{PATH}"),
        ] {
            assert!(RedeemUrl::parse(&accepted).is_some(), "{accepted}");
        }
        for ignored in [
            format!("http://0.0.0.0:5005{PATH}"),
            format!("http://[::]:5005{PATH}"),
            format!("http://[::ffff:127.0.0.1]:5005{PATH}"),
            format!("http://localhost.:5005{PATH}"),
            format!("https://localhost.:5005{PATH}"),
            format!("http://sub.localhost:5005{PATH}"),
            format!("http://127.0.0.1.nip.example:5005{PATH}"),
        ] {
            assert_eq!(RedeemUrl::parse(&ignored), None, "{ignored}");
        }
    }

    /// Neither `Debug` nor the log line of the setting shows more of the
    /// address than its host. An ignored value logs its host, if it has
    /// one, and that it is ignored.
    #[test]
    fn a_redeem_url_shows_and_logs_only_its_host() {
        let (logs, guard) = crate::test_logs::Logs::capture();
        let url = RedeemUrl::from_setting(Some(
            "https://redeem.example.meshy.ai/openapi/dcc/v1/import-tickets/redeem",
        ))
        .unwrap();
        assert_eq!(
            format!("{url:?}"),
            r#"RedeemUrl("redeem.example.meshy.ai")"#
        );
        for ignored in [
            "https://user:s3cr3t@creds.example.meshy.ai/private-path?token=t0k3n",
            "https://origin.example.meshy.ai",
            "not a url",
        ] {
            assert_eq!(RedeemUrl::from_setting(Some(ignored)), None, "{ignored}");
        }
        assert_eq!(RedeemUrl::from_setting(Some("  ")), None);
        assert_eq!(RedeemUrl::from_setting(None), None);
        drop(guard);
        let logged = logs.text();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 4, "{logged}");
        assert!(lines[0].contains("redeem.example.meshy.ai"), "{logged}");
        assert!(lines[1].contains("creds.example.meshy.ai"), "{logged}");
        assert!(lines[2].contains("origin.example.meshy.ai"), "{logged}");
        for line in &lines[1..] {
            assert!(line.contains("ignored"), "{logged}");
        }
        for secret in [
            "import-tickets",
            "s3cr3t",
            "private-path",
            "t0k3n",
            "user:",
            "not a url",
        ] {
            assert!(!logged.contains(secret), "{secret}: {logged}");
        }
    }

    #[test]
    fn cdn_url_validation_accepts_allowlisted_https_only() {
        for valid in [
            "https://assets.meshy.ai/models/abc/model.glb?sig=1",
            "https://cdn.meshy.ai/assets/model.fbx",
            "https://assets.meshy.cn/models/abc/model.glb",
            "https://cdn.meshy.cn/models/abc/model.obj",
            "https://ASSETS.MESHY.AI/models/abc/model.glb",
        ] {
            assert!(
                validate_meshy_cdn_url(valid).is_ok(),
                "expected valid CDN URL: {valid}"
            );
        }

        for rejected in [
            "http://assets.meshy.ai/models/model.glb",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://evil.example/model.glb",
            "https://assets.meshy.ai.evil.example/model.glb",
            "https://sub.assets.meshy.ai/model.glb",
            "https://user:pass@assets.meshy.ai/model.glb",
            "https://assets.meshy.ai:8443/model.glb",
            "https://127.0.0.1/model.glb",
        ] {
            assert!(
                validate_meshy_cdn_url(rejected).is_err(),
                "expected rejected URL: {rejected}"
            );
        }
    }

    #[test]
    fn extra_asset_hosts_accept_exact_dns_and_reject_wildcards_or_ips() {
        let parsed = extra_asset_hosts(
            " assets.example.test , CDN.EXAMPLE.TEST. , *.example.test , 127.0.0.1 , https://bad.example.test , localhost , bad:443 , user@host.test ",
        );
        assert_eq!(parsed, vec!["assets.example.test", "cdn.example.test"]);
    }

    #[test]
    fn dcc_type_maps_to_expected_consumer_tags() {
        assert_eq!(dcc_type_to_consumer("substance3d_painter"), "dcc:painter");
        assert_eq!(dcc_type_to_consumer("blender"), "dcc:blender");
        assert_eq!(dcc_type_to_consumer("3dsmax"), "dcc:max");
        assert_eq!(dcc_type_to_consumer("3ds_max"), "dcc:max");
        assert_eq!(dcc_type_to_consumer("houdini"), "dcc:houdini");
        assert_eq!(dcc_type_to_consumer("freecad"), "dcc:freecad");
        assert_eq!(dcc_type_to_consumer("openscad"), "dcc:openscad");
        assert_eq!(dcc_type_to_consumer("material-maker"), "dcc:material_maker");
    }
}
