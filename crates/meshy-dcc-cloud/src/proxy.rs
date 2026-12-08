//! The proxy for Core's requests to Meshy: sign-in and token refresh, Hosted
//! MCP calls, ticket redeems and CDN downloads.
//!
//! - `HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY` (or their lower-case forms)
//!   come first.
//! - Without them, the operating system's settings apply: on macOS the HTTP
//!   and HTTPS proxies of the network settings, their bypass list and
//!   "exclude simple hostnames"; on Windows `ProxyServer` and `ProxyOverride`
//!   of the user's Internet Settings. A gateway started at login sees no
//!   shell variables, so it needs these.
//! - `NO_PROXY` (or `no_proxy`) adds to the bypass list either way.
//! - A loopback address never goes through a proxy.
//! - What Core cannot read or does not support (an auto-config script, a SOCKS
//!   proxy, an unparsable value) leaves the requests direct, with a debug log.
//!
//! The settings are read again each time a client is built, so a proxy turned
//! on after the gateway started applies to the next request.
//!
//! Only these clients read the system settings. The HTTP library's own
//! system-proxy support stays off, so every other client in Core (requests to
//! the local gateway and the connectors, the Python wheel) is unchanged.

use std::fmt;
use std::net::IpAddr;

use reqwest::{ClientBuilder, Proxy};
use url::{Host, Url};

/// Which proxy, if any, a request to a given URL goes through.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ProxySettings {
    http: Option<Url>,
    https: Option<Url>,
    bypass: Bypass,
}

/// The hosts that never go through the proxy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Bypass {
    everything: bool,
    /// Host names without a dot (Windows `<local>`, macOS "exclude simple
    /// hostnames").
    simple_hostnames: bool,
    /// Lower case, without a leading dot; each also covers its subdomains.
    domains: Vec<String>,
    /// Address and prefix length.
    networks: Vec<(IpAddr, u8)>,
}

impl fmt::Debug for ProxySettings {
    /// Shows each proxy's scheme, host and port: never its credentials.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show = |proxy: &Option<Url>| {
            proxy.as_ref().map(|url| {
                format!(
                    "{}://{}:{}",
                    url.scheme(),
                    url.host_str().unwrap_or_default(),
                    url.port_or_known_default().unwrap_or_default()
                )
            })
        };
        f.debug_struct("ProxySettings")
            .field("http", &show(&self.http))
            .field("https", &show(&self.https))
            .field("bypass", &self.bypass)
            .finish()
    }
}

impl ProxySettings {
    /// The settings in effect now: the environment's, else the operating
    /// system's, else none.
    pub(crate) fn current() -> Self {
        let var = |name: &str| std::env::var(name).ok();
        let mut settings = Self::from_vars(var)
            .or_else(from_system)
            .unwrap_or_default();
        if let Some(no_proxy) = first_var(var, &["NO_PROXY", "no_proxy"]) {
            settings.bypass.add_all(no_proxy.split(','));
        }
        settings
    }

    /// The proxies the environment variables name, or `None` when they name
    /// none (`NO_PROXY` is read by [`ProxySettings::current`]).
    pub(crate) fn from_vars(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let all = first_var(&var, &["ALL_PROXY", "all_proxy"]);
        let https = first_var(&var, &["HTTPS_PROXY", "https_proxy"]).or_else(|| all.clone());
        let http = first_var(&var, &["HTTP_PROXY", "http_proxy"]).or(all);
        Self::with_proxies(http.as_deref(), https.as_deref())
    }

    /// Settings for the given proxy addresses (`host:port` or a URL), or
    /// `None` when neither is a usable HTTP(S) proxy.
    fn with_proxies(http: Option<&str>, https: Option<&str>) -> Option<Self> {
        let settings = Self {
            http: http.and_then(proxy_url),
            https: https.and_then(proxy_url),
            bypass: Bypass::default(),
        };
        (settings.http.is_some() || settings.https.is_some()).then_some(settings)
    }

    /// The proxy for a request to `target`, or `None` to connect directly.
    pub(crate) fn proxy_for(&self, target: &Url) -> Option<&Url> {
        let host = target.host()?;
        if is_loopback(&host) || self.bypass.covers(&host) {
            return None;
        }
        match target.scheme() {
            "https" => self.https.as_ref(),
            "http" => self.http.as_ref(),
            _ => None,
        }
    }

    /// Make `builder` use these settings, and nothing the HTTP library would
    /// pick up on its own.
    pub(crate) fn apply(self, builder: ClientBuilder) -> ClientBuilder {
        if self.http.is_none() && self.https.is_none() {
            return builder.no_proxy();
        }
        builder.proxy(Proxy::custom(move |target| self.proxy_for(target).cloned()))
    }
}

fn first_var(var: impl Fn(&str) -> Option<String>, names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|name| var(name))
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

/// An HTTP(S) proxy URL from `host:port` or a URL; anything else is ignored.
fn proxy_url(raw: &str) -> Option<Url> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    match Url::parse(&with_scheme) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host().is_some() => Some(url),
        Ok(url) => {
            tracing::debug!(
                scheme = url.scheme(),
                "only HTTP and HTTPS proxies are supported; connecting directly"
            );
            None
        }
        Err(_) => {
            tracing::debug!("the proxy setting is not a URL; connecting directly");
            None
        }
    }
}

fn is_loopback(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(name) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost")
        }
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

impl Bypass {
    fn add_all<'a>(&mut self, entries: impl IntoIterator<Item = &'a str>) {
        for entry in entries {
            self.add(entry);
        }
    }

    /// Add one entry of a bypass list: `*`, `<local>`, a domain (`.x.com`,
    /// `*.x.com`, `x.com`, with or without a port), an address, a CIDR
    /// network (`10.0.0.0/8`, the short macOS form `169.254/16`, `fe80::/10`)
    /// or a Windows address wildcard (`192.168.*`). Other wildcards are
    /// ignored.
    fn add(&mut self, raw: &str) {
        let entry = raw.trim().to_ascii_lowercase();
        if entry.is_empty() {
            return;
        }
        if entry == "*" {
            self.everything = true;
            return;
        }
        if entry == "<local>" {
            self.simple_hostnames = true;
            return;
        }
        // An address with a port bypasses on every port, like a domain with
        // one. A bare IPv6 address parses before any port is taken off.
        let network = |entry: &str| parse_network(entry).or_else(|| parse_ipv4_wildcard(entry));
        if let Some(network) = network(&entry).or_else(|| network(strip_port(&entry))) {
            self.networks.push(network);
            return;
        }
        let domain =
            strip_port(entry.trim_start_matches('*').trim_start_matches('.')).trim_end_matches('.');
        if domain.is_empty() || domain.contains(['*', '/', ':', '[', ']']) {
            tracing::debug!("ignored an unsupported proxy bypass entry");
            return;
        }
        self.domains.push(domain.to_string());
    }

    fn covers(&self, host: &Host<&str>) -> bool {
        if self.everything {
            return true;
        }
        match host {
            Host::Domain(name) => {
                let name = name.trim_end_matches('.').to_ascii_lowercase();
                (self.simple_hostnames && !name.contains('.'))
                    || self.domains.iter().any(|domain| {
                        name == *domain
                            || name
                                .strip_suffix(domain.as_str())
                                .is_some_and(|rest| rest.ends_with('.'))
                    })
            }
            Host::Ipv4(ip) => self.contains_ip(IpAddr::V4(*ip)),
            Host::Ipv6(ip) => self.contains_ip(IpAddr::V6(*ip)),
        }
    }

    fn contains_ip(&self, ip: IpAddr) -> bool {
        self.networks
            .iter()
            .any(|(network, prefix)| in_network(ip, *network, *prefix))
    }
}

fn in_network(ip: IpAddr, network: IpAddr, prefix: u8) -> bool {
    match (ip, network) {
        (IpAddr::V4(ip), IpAddr::V4(network)) => {
            let shift = 32 - u32::from(prefix.min(32));
            let mask = u32::MAX.checked_shl(shift).unwrap_or(0);
            u32::from(ip) & mask == u32::from(network) & mask
        }
        (IpAddr::V6(ip), IpAddr::V6(network)) => {
            let shift = 128 - u32::from(prefix.min(128));
            let mask = u128::MAX.checked_shl(shift).unwrap_or(0);
            u128::from(ip) & mask == u128::from(network) & mask
        }
        _ => false,
    }
}

/// An address or CIDR network, including the short IPv4 form macOS allows
/// (`169.254/16`).
fn parse_network(entry: &str) -> Option<(IpAddr, u8)> {
    let (address, prefix) = match entry.split_once('/') {
        Some((address, prefix)) => (address, Some(prefix.parse::<u8>().ok()?)),
        None => (entry, None),
    };
    let address = address.trim_start_matches('[').trim_end_matches(']');
    let ip = address.parse::<IpAddr>().ok().or_else(|| {
        // `169.254` with a prefix: the missing octets are zero.
        let octets: Vec<&str> = address.split('.').collect();
        (prefix.is_some()
            && (1..4).contains(&octets.len())
            && octets.iter().all(|octet| octet.parse::<u8>().is_ok()))
        .then(|| {
            let mut padded = octets.join(".");
            for _ in octets.len()..4 {
                padded.push_str(".0");
            }
            padded
        })?
        .parse()
        .ok()
    })?;
    let full = if ip.is_ipv4() { 32 } else { 128 };
    let prefix = prefix.unwrap_or(full);
    (prefix <= full).then_some((ip, prefix))
}

/// A Windows address wildcard such as `10.*` or `192.168.*.*`.
fn parse_ipv4_wildcard(entry: &str) -> Option<(IpAddr, u8)> {
    let parts: Vec<&str> = entry.split('.').collect();
    let fixed = parts.iter().take_while(|part| **part != "*").count();
    if parts.len() > 4 || fixed == parts.len() || !parts[fixed..].iter().all(|part| *part == "*") {
        return None;
    }
    let mut octets = [0u8; 4];
    for (octet, part) in octets.iter_mut().zip(&parts[..fixed]) {
        *octet = part.parse().ok()?;
    }
    Some((IpAddr::from(octets), u8::try_from(fixed * 8).ok()?))
}

fn strip_port(entry: &str) -> &str {
    match entry.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => entry,
    }
}

/// The proxy settings of macOS's network configuration.
#[cfg(target_os = "macos")]
fn from_system() -> Option<ProxySettings> {
    use system_configuration::core_foundation::array::CFArray;
    use system_configuration::core_foundation::base::{CFType, TCFType};
    use system_configuration::core_foundation::number::CFNumber;
    use system_configuration::core_foundation::string::CFString;
    use system_configuration::dynamic_store::SCDynamicStoreBuilder;

    let Some(proxies) = SCDynamicStoreBuilder::new("meshy-dcc")
        .build()
        .and_then(|store| store.get_proxies())
    else {
        tracing::debug!("could not read the system proxy settings; connecting directly");
        return None;
    };
    let get = |key: &'static str| proxies.find(CFString::from_static_string(key));
    let number = |key: &'static str| {
        get(key)
            .and_then(|value| value.downcast::<CFNumber>())
            .and_then(|value| value.to_i64())
    };
    let string = |key: &'static str| {
        get(key)
            .and_then(|value| value.downcast::<CFString>())
            .map(|value| value.to_string())
    };
    let proxy = |enable: &'static str, host: &'static str, port: &'static str| {
        if number(enable) != Some(1) {
            return None;
        }
        let host = string(host)?;
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host
        };
        // A port out of range counts as none.
        Some(
            match number(port).filter(|port| (1..=65_535).contains(port)) {
                Some(port) => format!("{host}:{port}"),
                None => host,
            },
        )
    };

    let http = proxy("HTTPEnable", "HTTPProxy", "HTTPPort");
    let https = proxy("HTTPSEnable", "HTTPSProxy", "HTTPSPort");
    if http.is_none() && https.is_none() {
        if number("ProxyAutoConfigEnable") == Some(1) || number("SOCKSEnable") == Some(1) {
            tracing::debug!(
                "the system proxy is an auto-config script or SOCKS proxy, which Meshy DCC does not use; connecting directly"
            );
        }
        return None;
    }
    let mut settings = ProxySettings::with_proxies(http.as_deref(), https.as_deref())?;
    settings.bypass.simple_hostnames = number("ExcludeSimpleHostnames") == Some(1);
    if let Some(list) = get("ExceptionsList").and_then(|value| value.downcast::<CFArray>()) {
        for item in list.iter() {
            if item.is_null() {
                continue;
            }
            // SAFETY: the pointer is not null, and the array holds Core
            // Foundation objects for as long as `list` lives; the get rule
            // retains each one for its wrapper.
            let item = unsafe { CFType::wrap_under_get_rule(*item) };
            if let Some(entry) = item.downcast::<CFString>() {
                settings.bypass.add(&entry.to_string());
            }
        }
    }
    Some(settings)
}

/// The proxy settings of the user's Windows Internet Settings.
#[cfg(windows)]
fn from_system() -> Option<ProxySettings> {
    let Ok(key) = windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
    else {
        tracing::debug!("could not read the system proxy settings; connecting directly");
        return None;
    };
    if key.get_u32("ProxyEnable").unwrap_or(0) == 0 {
        if key.get_string("AutoConfigURL").is_ok() {
            tracing::debug!(
                "the system proxy is an auto-config script, which Meshy DCC does not use; connecting directly"
            );
        }
        return None;
    }
    let server = key.get_string("ProxyServer").ok()?;
    let bypass = key.get_string("ProxyOverride").ok();
    from_windows_values(&server, bypass.as_deref())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn from_system() -> Option<ProxySettings> {
    None
}

/// Settings from Windows `ProxyServer` (`host:port`, or per scheme as
/// `http=host:port;https=host:port`) and `ProxyOverride` (`;`-separated).
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn from_windows_values(server: &str, bypass: Option<&str>) -> Option<ProxySettings> {
    let (http, https) = if server.contains('=') {
        let mut http = None;
        let mut https = None;
        for part in server.split(';') {
            match part.split_once('=') {
                Some((scheme, address)) if scheme.trim().eq_ignore_ascii_case("http") => {
                    http = Some(address.trim());
                }
                Some((scheme, address)) if scheme.trim().eq_ignore_ascii_case("https") => {
                    https = Some(address.trim());
                }
                _ => {}
            }
        }
        (http, https)
    } else {
        (Some(server), Some(server))
    };
    let mut settings = ProxySettings::with_proxies(http, https)?;
    if let Some(bypass) = bypass {
        settings.bypass.add_all(bypass.split(';'));
    }
    Some(settings)
}

#[cfg(test)]
#[path = "proxy_tests.rs"]
pub(crate) mod tests;
