//! Proxy settings: environment, system values, bypass lists, and requests
//! through a mock proxy.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    move |name| map.get(name).cloned()
}

fn url(raw: &str) -> Url {
    Url::parse(raw).unwrap()
}

/// The proxy for `target`, as `host:port`.
fn via(settings: &ProxySettings, target: &str) -> Option<String> {
    settings.proxy_for(&url(target)).map(|proxy| {
        format!(
            "{}:{}",
            proxy.host_str().unwrap(),
            proxy.port_or_known_default().unwrap()
        )
    })
}

#[test]
fn environment_variables_name_the_proxy_per_scheme() {
    let settings = ProxySettings::from_vars(vars(&[
        ("HTTPS_PROXY", "secure.proxy:3129"),
        ("http_proxy", "http://plain.proxy:3128"),
    ]))
    .unwrap();
    assert_eq!(
        via(&settings, "https://api.meshy.ai/x").as_deref(),
        Some("secure.proxy:3129")
    );
    assert_eq!(
        via(&settings, "http://api.meshy.ai/x").as_deref(),
        Some("plain.proxy:3128")
    );

    // ALL_PROXY covers a scheme without its own variable.
    let settings = ProxySettings::from_vars(vars(&[
        ("all_proxy", "all.proxy:8080"),
        ("HTTP_PROXY", "plain.proxy:3128"),
    ]))
    .unwrap();
    assert_eq!(
        via(&settings, "https://assets.meshy.ai/m.glb").as_deref(),
        Some("all.proxy:8080")
    );
    assert_eq!(
        via(&settings, "http://example.com/").as_deref(),
        Some("plain.proxy:3128")
    );

    // Upper case first; an empty value is unset.
    let settings = ProxySettings::from_vars(vars(&[
        ("HTTPS_PROXY", "  "),
        ("https_proxy", "lower.proxy:1"),
    ]))
    .unwrap();
    assert_eq!(
        via(&settings, "https://api.meshy.ai/").as_deref(),
        Some("lower.proxy:1")
    );

    // Nothing usable: the system settings decide.
    for unusable in [
        vars(&[]),
        vars(&[("HTTPS_PROXY", "")]),
        vars(&[("HTTPS_PROXY", "socks5://socks.proxy:1080")]),
        vars(&[("HTTPS_PROXY", "http://")]),
        vars(&[("NO_PROXY", "*")]),
    ] {
        assert_eq!(ProxySettings::from_vars(unusable), None);
    }
}

#[test]
fn loopback_never_goes_through_the_proxy() {
    let mut settings = ProxySettings::with_proxies(Some("proxy:1"), Some("proxy:1")).unwrap();
    for target in [
        "http://127.0.0.1:19765/health",
        "https://127.8.9.10/",
        "http://[::1]:8080/",
        "http://[::ffff:127.0.0.1]/",
        "http://localhost:3000/",
        "https://LOCALHOST./",
        "http://issuer.localhost/",
    ] {
        assert_eq!(via(&settings, target), None, "{target}");
    }
    assert!(via(&settings, "https://api.meshy.ai/").is_some());
    // Not even when nothing else is bypassed and the list is empty.
    settings.bypass = Bypass::default();
    assert_eq!(via(&settings, "http://127.0.0.1/"), None);
}

#[test]
fn bypass_lists_cover_domains_networks_and_simple_names() {
    let mut settings = ProxySettings::with_proxies(Some("proxy:1"), Some("proxy:1")).unwrap();
    // The forms macOS's bypass list and NO_PROXY use.
    settings.bypass.add_all([
        "*.local",
        "169.254/16",
        "10.0.0.0/8",
        "Example.com",
        ".corp.example",
        "fe80::/10",
        "intranet.test:8443",
        "192.0.2.7",
        "198.51.100.7:8080",
        "[2001:db8::5]:8443",
        "",
        "ex*ample.org",
    ]);
    for direct in [
        "http://printer.local/",
        "http://169.254.10.20/",
        "https://10.2.3.4/",
        "https://example.com/",
        "https://cdn.EXAMPLE.com./a",
        "https://corp.example/",
        "https://a.b.corp.example/",
        "http://[fe80::1]/",
        "https://intranet.test/",
        "http://192.0.2.7:81/",
        "https://198.51.100.7/",
        "https://[2001:db8::5]/",
    ] {
        assert_eq!(via(&settings, direct), None, "{direct}");
    }
    for proxied in [
        "https://api.meshy.ai/",
        "https://notexample.com/",
        "https://example.com.evil.test/",
        "https://11.0.0.1/",
        "https://192.0.2.8/",
        "https://198.51.100.8/",
        "https://[2001:db8::6]/",
        "https://ex-ample.org/",
        "https://intranet/",
    ] {
        assert!(via(&settings, proxied).is_some(), "{proxied}");
    }

    settings.bypass.simple_hostnames = true;
    assert_eq!(via(&settings, "https://intranet/"), None);
    assert!(via(&settings, "https://api.meshy.ai/").is_some());

    settings.bypass.add("*");
    assert_eq!(via(&settings, "https://api.meshy.ai/"), None);
}

#[test]
fn windows_internet_settings_are_read() {
    let settings = from_windows_values(
        "proxy.corp:8080",
        Some("<local>;*.contoso.com;192.168.*;10.*.*.*"),
    )
    .unwrap();
    assert_eq!(
        via(&settings, "https://api.meshy.ai/").as_deref(),
        Some("proxy.corp:8080")
    );
    assert_eq!(
        via(&settings, "http://example.com/").as_deref(),
        Some("proxy.corp:8080")
    );
    for direct in [
        "https://intranet/",
        "https://www.contoso.com/",
        "https://192.168.40.2/",
        "https://10.200.1.1/",
    ] {
        assert_eq!(via(&settings, direct), None, "{direct}");
    }
    assert!(via(&settings, "https://192.169.0.1/").is_some());
    assert!(via(&settings, "https://11.0.0.1/").is_some());

    // One proxy per scheme; others (SOCKS, FTP) are not used.
    let settings = from_windows_values(
        "ftp=ftp.proxy:21;http=plain.proxy:80;https=secure.proxy:443",
        None,
    )
    .unwrap();
    assert_eq!(
        via(&settings, "http://example.com/").as_deref(),
        Some("plain.proxy:80")
    );
    assert_eq!(
        via(&settings, "https://example.com/").as_deref(),
        Some("secure.proxy:443")
    );
    assert_eq!(from_windows_values("socks=socks.proxy:1080", None), None);
    assert_eq!(from_windows_values("", None), None);
}

#[test]
fn debug_output_hides_proxy_credentials() {
    let settings = ProxySettings::from_vars(vars(&[(
        "HTTPS_PROXY",
        "http://someone:hunter2@proxy.corp:3128",
    )]))
    .unwrap();
    let shown = format!("{settings:?}");
    assert!(shown.contains("proxy.corp:3128"), "{shown}");
    assert!(!shown.contains("hunter2"), "{shown}");
    assert!(!shown.contains("someone"), "{shown}");
}

/// A proxy on this computer that answers every request with `body` and
/// records each request's head (request line and headers).
pub(crate) async fn mock_proxy(body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let log = log.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte).await {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&head).to_string();
                let connect = head.starts_with("CONNECT ");
                log.lock().push(head);
                if connect {
                    // Refuse the tunnel: the request was seen, that is all.
                    let _ = stream
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    (addr, seen)
}

#[tokio::test]
async fn clients_use_the_proxy_except_for_loopback() {
    let (proxy, seen) = mock_proxy("via-proxy").await;
    let (direct, direct_seen) = mock_proxy("direct").await;
    let address = format!("http://someone:p%40ss@{proxy}");
    let settings = ProxySettings::with_proxies(Some(&address), Some(&address)).unwrap();
    let client = settings.apply(reqwest::Client::builder()).build().unwrap();

    let body = client
        .get("http://model.meshy.test/a.glb")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "via-proxy");
    let head = seen.lock()[0].clone();
    assert!(
        head.starts_with("GET http://model.meshy.test/a.glb HTTP/1.1\r\n"),
        "{head}"
    );
    // The credentials in the proxy URL authenticate to the proxy.
    assert!(
        head.to_ascii_lowercase()
            .contains("proxy-authorization: basic c29tzw9uztpwqhnz"),
        "{head}"
    );

    let body = client
        .get(format!("http://{direct}/health"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "direct");
    assert_eq!(seen.lock().len(), 1);
    assert!(direct_seen.lock()[0].starts_with("GET /health HTTP/1.1\r\n"));

    // An HTTPS request asks the proxy for a tunnel.
    let err = client
        .get("https://assets.meshy.test/m.glb")
        .send()
        .await
        .expect_err("the mock proxy refuses tunnels");
    assert!(!err.is_builder(), "{err:?}");
    assert!(
        seen.lock()
            .iter()
            .any(|head| head.starts_with("CONNECT assets.meshy.test:443 HTTP/1.1\r\n")),
        "{:?}",
        seen.lock()
    );

    // No settings: direct, whatever the environment says.
    let client = ProxySettings::default()
        .apply(reqwest::Client::builder())
        .build()
        .unwrap();
    let body = client
        .get(format!("http://{direct}/again"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "direct");
}

#[test]
fn reading_this_computers_settings_never_fails() {
    // Whatever this computer has set, reading it neither fails nor sends
    // loopback requests to a proxy.
    let _ = from_system();
    let settings = ProxySettings::current();
    assert_eq!(via(&settings, "http://127.0.0.1:1/"), None);
}
