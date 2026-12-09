//! Allowlisted Meshy CDN asset download, SHA-256 and safe archive staging.
//!
//! Shared by every import path of the gateway; the CDN host list is
//! [`crate::CDN_ALLOWED_HOSTS`].
//!
//! Security properties:
//! - Strict HTTPS allowlist ([`crate::CDN_ALLOWED_HOSTS`] plus exact hosts from
//!   [`crate::profile::ENV_ALLOWED_ASSET_HOSTS`]), with no wildcards and no userinfo.
//! - Custom redirect policy that rejects redirects to non-allowlisted hosts or
//!   private/loopback/link-local IP addresses (SSRF protection).
//! - DNS resolution pre-check rejecting private/loopback/link-local targets,
//!   except the `198.18.0.0/15` addresses proxy software in TUN mode answers
//!   with. Through a proxy ([`crate::proxy`]) the proxy resolves the name, so
//!   there is no pre-check; the allowlist and redirect checks still apply.
//! - Never sends `Authorization` or `Cookie` headers to signed CDN URLs.
//! - Streams directly to a temp file with a strict byte cap (default 1 GiB,
//!   tightened per adapter `max_file_size_mb`) while computing SHA-256.
//! - Safe zip archive extraction rejecting `..`, absolute paths, symlinks,
//!   excessive file counts, and decompression size bombs.
//! - Stages assets into a unique directory and writes an atomic `handoff-receipt.json`.

use std::fs::{self, File};
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;
use uuid::Uuid;

use crate::profile::{CDN_ALLOWED_HOSTS, ENV_ALLOWED_ASSET_HOSTS, extra_asset_hosts};
use crate::proxy::ProxySettings;

/// Default maximum asset download size (1 GiB).
pub const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 1024 * 1024 * 1024;

/// Empty file that marks a staging directory this version created, so the
/// cleanup of leftover directories never removes one an earlier release
/// left for a scene that may still refer to it.
pub const STAGING_MARKER: &str = ".import-staging";

/// Maximum redirect hops permitted during an asset download.
const MAX_REDIRECT_HOPS: usize = 5;

/// Maximum files permitted inside a single zip archive.
const MAX_ZIP_ENTRIES: usize = 1024;

/// Formats whose files are zip archives themselves.
const ZIP_CONTAINER_FORMATS: &[&str] = &["usdz", "3mf"];
const TEXTURE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "tga", "exr", "webp", "bmp", "tif", "tiff",
];

/// Removes a staging directory when staging into it fails.
struct StagingCleanup(Option<PathBuf>);

impl StagingCleanup {
    /// Staging succeeded: keep the directory.
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// Asset staged on disk by [`AssetFetcher`] with its verified SHA-256 digest.
#[derive(Debug, Clone)]
pub struct StagedAsset {
    /// Directory containing the staged asset and `handoff-receipt.json`.
    pub staging_dir: PathBuf,
    /// Primary model file path passed to the adapter's import tool.
    pub primary_file: PathBuf,
    /// Optional directory containing extracted textures.
    pub texture_dir: Option<PathBuf>,
    /// Texture images extracted next to the model, sorted.
    pub texture_files: Vec<PathBuf>,
    /// Verified lowercase hex SHA-256 of the downloaded payload.
    pub sha256: String,
    /// Normalized format string (e.g. `"glb"`, `"fbx"`, `"obj"`).
    pub format: String,
    /// Total downloaded bytes.
    pub bytes: u64,
    /// Path to the written `handoff-receipt.json`.
    pub receipt_path: PathBuf,
}

/// Structured error returned by [`AssetFetcher`].
#[derive(Debug, thiserror::Error)]
pub enum AssetFetchError {
    #[error("invalid asset URL: {0}")]
    InvalidUrl(String),
    #[error("asset URL host or scheme is not allowlisted: {0}")]
    DisallowedUrl(String),
    #[error("asset redirect blocked by SSRF policy: {0}")]
    BlockedRedirect(String),
    #[error("asset exceeds maximum allowed size ({limit_bytes} bytes)")]
    FileTooLarge { limit_bytes: u64 },
    #[error("asset download failed: {0}")]
    DownloadFailed(String),
    #[error("asset download failed: CDN returned HTTP {status}")]
    CdnStatus {
        status: reqwest::StatusCode,
        /// For a 429, the wait its `Retry-After` names: 1 to 10 seconds.
        retry_after: Option<Duration>,
    },
    #[error("unsafe archive rejected: {0}")]
    UnsafeArchive(String),
    #[error("archive exceeded decompression size limit ({limit_bytes} bytes)")]
    DecompressionBomb { limit_bytes: u64 },
    #[error("staging I/O failed: {0}")]
    Io(String),
    #[error("archive does not hold exactly one model of the requested format: {0}")]
    AssetFormatMismatch(String),
}

impl AssetFetchError {
    #[must_use]
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidUrl(_) | Self::DisallowedUrl(_) => "invalid_url",
            Self::BlockedRedirect(_) => "blocked_redirect",
            Self::FileTooLarge { .. } => "file_too_large",
            Self::DownloadFailed(_) | Self::CdnStatus { .. } => "download_failed",
            Self::UnsafeArchive(_) => "unsafe_archive",
            Self::DecompressionBomb { .. } => "decompression_bomb",
            Self::Io(_) => "staging_io_error",
            Self::AssetFormatMismatch(_) => "asset_format_mismatch",
        }
    }

    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::DownloadFailed(_) | Self::CdnStatus { .. })
    }

    /// Whether fetching the same URL again may succeed: the network failed,
    /// or the CDN answered with a server error, a timeout or a rate limit.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::DownloadFailed(_) => true,
            Self::CdnStatus { status, .. } => {
                status.is_server_error()
                    || *status == reqwest::StatusCode::REQUEST_TIMEOUT
                    || *status == reqwest::StatusCode::TOO_MANY_REQUESTS
            }
            _ => false,
        }
    }

    /// The wait a rate-limited CDN named before fetching again, if any.
    #[must_use]
    pub const fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::CdnStatus { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// Receipt written atomically into each unique staging directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffReceipt {
    pub schema_version: u32,
    pub request_id: String,
    pub sha256: String,
    pub format: String,
    pub primary_file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub texture_dir: Option<String>,
    pub bytes: u64,
    pub staged_at_unix: u64,
}

/// Policy governing allowed asset URLs and redirects.
#[derive(Debug, Clone)]
pub struct AssetUrlPolicy {
    allowed_hosts: Vec<String>,
    allow_http: bool,
    allow_private_ips: bool,
    allowed_ports: Option<Vec<u16>>,
}

impl Default for AssetUrlPolicy {
    fn default() -> Self {
        Self {
            allowed_hosts: CDN_ALLOWED_HOSTS.iter().map(|h| (*h).to_string()).collect(),
            allow_http: false,
            allow_private_ips: false,
            allowed_ports: None,
        }
    }
}

impl AssetUrlPolicy {
    /// Construct the default policy, appending any exact validated hostnames
    /// from [`ENV_ALLOWED_ASSET_HOSTS`].
    #[must_use]
    pub fn from_env() -> Self {
        let mut policy = Self::default();
        if let Ok(raw) = std::env::var(ENV_ALLOWED_ASSET_HOSTS) {
            for host in extra_asset_hosts(&raw) {
                if !policy
                    .allowed_hosts
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&host))
                {
                    policy.allowed_hosts.push(host);
                }
            }
        }
        policy
    }

    /// Validate a parsed URL against scheme, userinfo, host allowlist, port, and IP rules.
    pub fn validate_parsed_url(&self, url: &Url) -> Result<(), AssetFetchError> {
        let scheme = url.scheme();
        if scheme == "https" {
            // always allowed if host passes
        } else if scheme == "http" && self.allow_http {
            // test-only loopback mode
        } else {
            return Err(AssetFetchError::DisallowedUrl(format!(
                "scheme '{scheme}' is not permitted; only https is allowed"
            )));
        }

        if !url.username().is_empty() || url.password().is_some() {
            return Err(AssetFetchError::DisallowedUrl(
                "embedded credentials in asset URL are not allowed".to_string(),
            ));
        }

        let Some(host_str) = url.host_str() else {
            return Err(AssetFetchError::InvalidUrl(
                "URL is missing a host".to_string(),
            ));
        };
        let normalized_host = host_str.trim_end_matches('.').to_ascii_lowercase();

        if let Some(ip) = parse_host_ip(url)
            && !self.allow_private_ips
            && is_non_global_ip(ip)
        {
            return Err(AssetFetchError::DisallowedUrl(format!(
                "non-public IP address '{ip}' is blocked"
            )));
        }

        if !self
            .allowed_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&normalized_host))
        {
            return Err(AssetFetchError::DisallowedUrl(format!(
                "host '{normalized_host}' is not in the asset allowlist"
            )));
        }

        if let Some(ref ports) = self.allowed_ports {
            let port = url.port_or_known_default().unwrap_or(0);
            if !ports.contains(&port) {
                return Err(AssetFetchError::DisallowedUrl(format!(
                    "port {port} is not in the allowed port set"
                )));
            }
        } else if !self.allow_http
            && let Some(port) = url.port()
            && port != 443
        {
            return Err(AssetFetchError::DisallowedUrl(format!(
                "non-standard HTTPS port {port} is not allowed"
            )));
        }

        Ok(())
    }

    /// Validate a raw URL string, rejecting local filesystem paths and invalid URLs.
    pub fn validate_url_str(&self, raw: &str) -> Result<Url, AssetFetchError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(AssetFetchError::InvalidUrl("URL is empty".to_string()));
        }
        if trimmed.starts_with('/')
            || trimmed.starts_with('\\')
            || trimmed.starts_with("~/")
            || trimmed.starts_with("file:")
            || (trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':')
        {
            return Err(AssetFetchError::DisallowedUrl(
                "local filesystem paths are not accepted".to_string(),
            ));
        }
        let parsed =
            Url::parse(trimmed).map_err(|err| AssetFetchError::InvalidUrl(err.to_string()))?;
        self.validate_parsed_url(&parsed)?;
        Ok(parsed)
    }
}

fn parse_host_ip(url: &Url) -> Option<IpAddr> {
    match url.host()? {
        url::Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        url::Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
        url::Host::Domain(domain) => domain.parse::<IpAddr>().ok(),
    }
}

/// True for loopback, private, link-local, unspecified, CGNAT, multicast, broadcast,
/// or documentation IP ranges that must never be reached by SSRF.
#[must_use]
fn is_non_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_global_ipv4(v4),
        IpAddr::V6(v6) => is_non_global_ipv6(v6),
    }
}

fn is_non_global_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        // 100.64.0.0/10 (Carrier-grade NAT)
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        // 0.0.0.0/8 ("this network")
        || octets[0] == 0
        // 192.0.0.0/24, 198.18.0.0/15 (benchmarking), 240.0.0.0/4 (reserved)
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
        || octets[0] >= 240
}

/// `198.18.0.0/15`: set aside for benchmarks (RFC 2544), never routed on the
/// internet nor used for local networks. Proxy software in TUN mode answers
/// DNS with fake addresses from it and carries the connection itself, so an
/// allowlisted CDN name resolving there is the proxy at work. An address
/// written in the URL itself is still refused.
fn is_tun_fake_ip(ip: IpAddr) -> bool {
    let v4 = match ip {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4,
            None => return false,
        },
    };
    let octets = v4.octets();
    octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)
}

/// Whether an address an allowlisted host name resolved to may be
/// downloaded from.
fn resolved_address_allowed(ip: IpAddr) -> bool {
    !is_non_global_ip(ip) || is_tun_fake_ip(ip)
}

fn is_non_global_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return is_non_global_ipv4(mapped);
    }
    let seg0 = v6.segments()[0];
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        // Unique local addresses fc00::/7
        || (seg0 & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (seg0 & 0xffc0) == 0xfe80
}

/// Controlled downloader and safe archive stager for asset imports.
#[derive(Clone)]
pub struct AssetFetcher {
    policy: Arc<AssetUrlPolicy>,
    /// Read for each download, so a proxy turned on after the gateway
    /// started applies.
    proxy: Arc<dyn Fn() -> ProxySettings + Send + Sync>,
    staging_root: PathBuf,
    default_max_bytes: u64,
    max_extracted_bytes: u64,
}

impl AssetFetcher {
    /// Construct the production `AssetFetcher` with strict HTTPS allowlist and SSRF protection.
    #[must_use]
    pub fn new() -> Self {
        let staging_root = default_staging_root();
        Self::with_policy(
            AssetUrlPolicy::from_env(),
            staging_root,
            DEFAULT_MAX_DOWNLOAD_BYTES,
            DEFAULT_MAX_DOWNLOAD_BYTES.saturating_mul(2),
        )
    }

    /// Test-only constructor allowing loopback HTTP downloads to a controlled test server.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn for_loopback_test(
        allowed_hosts: Vec<String>,
        allowed_ports: Option<Vec<u16>>,
        staging_root: PathBuf,
        max_download_bytes: u64,
        max_extracted_bytes: u64,
    ) -> Self {
        let policy = AssetUrlPolicy {
            allowed_hosts,
            allow_http: true,
            allow_private_ips: true,
            allowed_ports,
        };
        Self::with_policy(
            policy,
            staging_root,
            max_download_bytes,
            max_extracted_bytes,
        )
    }

    /// An HTTPS-only fetcher for `allowed_hosts` that always uses `proxy`.
    #[cfg(test)]
    fn through_proxy_for_test(
        allowed_hosts: Vec<String>,
        proxy: ProxySettings,
        staging_root: PathBuf,
    ) -> Self {
        let mut fetcher = Self::with_policy(
            AssetUrlPolicy {
                allowed_hosts,
                ..AssetUrlPolicy::default()
            },
            staging_root,
            DEFAULT_MAX_DOWNLOAD_BYTES,
            DEFAULT_MAX_DOWNLOAD_BYTES,
        );
        fetcher.proxy = Arc::new(move || proxy.clone());
        fetcher
    }

    fn with_policy(
        policy: AssetUrlPolicy,
        staging_root: PathBuf,
        default_max_bytes: u64,
        max_extracted_bytes: u64,
    ) -> Self {
        // Test downloads from this computer never go through a proxy.
        let proxy: Arc<dyn Fn() -> ProxySettings + Send + Sync> = if policy.allow_private_ips {
            Arc::new(ProxySettings::default)
        } else {
            Arc::new(ProxySettings::current)
        };
        Self {
            policy: Arc::new(policy),
            proxy,
            staging_root,
            default_max_bytes,
            max_extracted_bytes,
        }
    }

    /// A client that follows at most [`MAX_REDIRECT_HOPS`] redirects, each to
    /// an allowed URL, through `proxy`.
    fn client(&self, proxy: ProxySettings) -> Result<reqwest::Client, AssetFetchError> {
        let policy = self.policy.clone();
        let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_REDIRECT_HOPS {
                return attempt.error(io::Error::other(format!(
                    "redirect limit ({MAX_REDIRECT_HOPS}) exceeded"
                )));
            }
            if let Err(err) = policy.validate_parsed_url(attempt.url()) {
                return attempt.error(io::Error::other(format!("redirect target blocked: {err}")));
            }
            attempt.follow()
        });
        let builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .redirect(redirect_policy)
            .user_agent(format!("meshy-dcc-gateway/{}", env!("CARGO_PKG_VERSION")));
        proxy.apply(builder).build().map_err(|_| {
            AssetFetchError::DownloadFailed("could not start the download client".to_string())
        })
    }

    /// Directory under which each download gets its own staging directory.
    #[must_use]
    pub fn staging_root(&self) -> &Path {
        &self.staging_root
    }

    /// Validate `raw_url` synchronously before admitting an async job.
    pub fn validate_url(&self, raw_url: &str) -> Result<Url, AssetFetchError> {
        self.policy.validate_url_str(raw_url)
    }

    /// Download, verify, optionally extract, and stage an asset with a handoff receipt.
    pub async fn fetch_and_stage(
        &self,
        raw_url: &str,
        request_id: &str,
        format: &str,
        name: Option<&str>,
        adapter_max_file_size_mb: Option<u64>,
    ) -> Result<StagedAsset, AssetFetchError> {
        let url = self.validate_url(raw_url)?;
        let proxy = (self.proxy)();
        // Through a proxy, the proxy resolves the name: what this computer
        // would resolve it to says nothing about where the request goes.
        if !self.policy.allow_private_ips && proxy.proxy_for(&url).is_none() {
            self.verify_dns_targets_public(&url).await?;
        }
        let client = self.client(proxy)?;

        let effective_cap = match adapter_max_file_size_mb {
            Some(mb) if mb > 0 => self.default_max_bytes.min(mb.saturating_mul(1024 * 1024)),
            _ => self.default_max_bytes,
        };

        // Never attach Authorization or Cookie headers to signed CDN URLs.
        let response = client.get(url.clone()).send().await.map_err(|err| {
            let detail = format!("{err:?}");
            if err.is_redirect()
                || detail.contains("redirect target blocked")
                || detail.contains("redirect limit")
            {
                AssetFetchError::BlockedRedirect(err.to_string())
            } else {
                AssetFetchError::DownloadFailed(err.to_string())
            }
        })?;

        // Re-validate the final URL after any redirects.
        if let Err(err) = self.policy.validate_parsed_url(response.url()) {
            return Err(AssetFetchError::BlockedRedirect(err.to_string()));
        }

        if !response.status().is_success() {
            let status = response.status();
            let retry_after = (status == reqwest::StatusCode::TOO_MANY_REQUESTS)
                .then(|| crate::short_retry_after(response.headers()))
                .flatten();
            return Err(AssetFetchError::CdnStatus {
                status,
                retry_after,
            });
        }

        if let Some(content_len) = response.content_length()
            && content_len > effective_cap
        {
            return Err(AssetFetchError::FileTooLarge {
                limit_bytes: effective_cap,
            });
        }

        let safe_req = sanitize_filename_component(request_id, "req");
        let staging_dir = self
            .staging_root
            .join(format!("{safe_req}-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&staging_dir)
            .map_err(|err| AssetFetchError::Io(format!("create staging dir: {err}")))?;
        let mut cleanup = StagingCleanup(Some(staging_dir.clone()));
        fs::write(staging_dir.join(STAGING_MARKER), b"")
            .map_err(|err| AssetFetchError::Io(format!("mark staging dir: {err}")))?;

        let temp_path = staging_dir.join("download.part");
        let mut out_file = tokio::fs::File::create(&temp_path)
            .await
            .map_err(|err| AssetFetchError::Io(format!("create temp file: {err}")))?;

        let mut hasher = Sha256::new();
        let mut total_bytes: u64 = 0;
        let mut magic_prefix = Vec::with_capacity(4);
        let mut stream = response.bytes_stream();

        while let Some(chunk_res) = stream.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(err) => {
                    let _ = tokio::fs::remove_dir_all(&staging_dir).await;
                    return Err(AssetFetchError::DownloadFailed(err.to_string()));
                }
            };
            total_bytes = total_bytes.saturating_add(chunk.len() as u64);
            if total_bytes > effective_cap {
                drop(out_file);
                let _ = tokio::fs::remove_dir_all(&staging_dir).await;
                return Err(AssetFetchError::FileTooLarge {
                    limit_bytes: effective_cap,
                });
            }
            if magic_prefix.len() < 4 {
                let need = 4 - magic_prefix.len();
                let take = need.min(chunk.len());
                magic_prefix.extend_from_slice(&chunk[..take]);
            }
            hasher.update(&chunk);
            if let Err(err) = out_file.write_all(&chunk).await {
                drop(out_file);
                let _ = tokio::fs::remove_dir_all(&staging_dir).await;
                return Err(AssetFetchError::Io(format!("write chunk: {err}")));
            }
        }
        out_file
            .flush()
            .await
            .map_err(|err| AssetFetchError::Io(format!("flush temp file: {err}")))?;
        drop(out_file);

        let sha256 = hex_encode(&hasher.finalize());
        let normalized_format = format.trim().to_ascii_lowercase();
        // USDZ and 3MF files are zip containers themselves: only a URL that
        // names a `.zip` is unpacked for them.
        let url_names_zip = url.path().to_ascii_lowercase().ends_with(".zip");
        let is_zip = url_names_zip
            || (!ZIP_CONTAINER_FORMATS.contains(&normalized_format.as_str())
                && magic_prefix.as_slice() == b"PK\x03\x04");

        let (primary_file, texture_files, effective_format) = if is_zip {
            let extracted_dir = staging_dir.join("extracted");
            let max_uncompressed = self
                .max_extracted_bytes
                .min(effective_cap.saturating_mul(2).max(effective_cap));
            let archive_path = temp_path.clone();
            let extracted_dir_clone = extracted_dir.clone();
            let requested_fmt = normalized_format.clone();
            // The unpacking holds the cleanup while it runs. Dropping this
            // fetch (a cancelled import) does not stop it, so the staging
            // directory is removed once it no longer writes there.
            let unpacking_cleanup = std::mem::replace(&mut cleanup, StagingCleanup(None));
            let (extract_res, returned_cleanup) = tokio::task::spawn_blocking(move || {
                let found = extract_zip_safely(
                    &archive_path,
                    &extracted_dir_clone,
                    max_uncompressed,
                    MAX_ZIP_ENTRIES,
                )
                .and_then(|()| locate_extracted_assets(&extracted_dir_clone, &requested_fmt));
                (found, unpacking_cleanup)
            })
            .await
            .map_err(|err| AssetFetchError::Io(format!("extract task failed: {err}")))?;
            cleanup = returned_cleanup;

            let _ = fs::remove_file(&temp_path);
            match extract_res {
                Ok(found) => found,
                Err(err) => {
                    let _ = fs::remove_dir_all(&staging_dir);
                    return Err(err);
                }
            }
        } else {
            let stem = sanitize_filename_component(name.unwrap_or("asset"), "asset");
            let ext = if normalized_format.is_empty() {
                "glb".to_string()
            } else {
                normalized_format.clone()
            };
            let final_path = staging_dir.join(format!("{stem}.{ext}"));
            fs::rename(&temp_path, &final_path)
                .map_err(|err| AssetFetchError::Io(format!("finalize staged file: {err}")))?;
            (final_path, Vec::new(), ext)
        };
        let texture_dir = texture_files
            .first()
            .and_then(|path| path.parent().map(Path::to_path_buf));

        let receipt_path = staging_dir.join("handoff-receipt.json");
        let receipt = HandoffReceipt {
            schema_version: 1,
            request_id: request_id.to_string(),
            sha256: sha256.clone(),
            format: effective_format.clone(),
            primary_file: primary_file.to_string_lossy().into_owned(),
            texture_dir: texture_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            bytes: total_bytes,
            staged_at_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        };
        write_receipt_atomic(&receipt_path, &receipt)?;
        cleanup.disarm();

        Ok(StagedAsset {
            staging_dir,
            primary_file,
            texture_dir,
            texture_files,
            sha256,
            format: effective_format,
            bytes: total_bytes,
            receipt_path,
        })
    }

    async fn verify_dns_targets_public(&self, url: &Url) -> Result<(), AssetFetchError> {
        let Some(host) = url.host_str() else {
            return Err(AssetFetchError::InvalidUrl("missing host".to_string()));
        };
        let port = url.port_or_known_default().unwrap_or(443);
        let addrs = tokio::net::lookup_host((host, port)).await.map_err(|err| {
            AssetFetchError::DownloadFailed(format!("DNS resolution failed: {err}"))
        })?;
        let mut saw_any = false;
        for addr in addrs {
            saw_any = true;
            if !resolved_address_allowed(addr.ip()) {
                return Err(AssetFetchError::DisallowedUrl(format!(
                    "host '{host}' resolved to non-public IP {}",
                    addr.ip()
                )));
            }
        }
        if !saw_any {
            return Err(AssetFetchError::DownloadFailed(format!(
                "host '{host}' resolved to no addresses"
            )));
        }
        Ok(())
    }
}

impl Default for AssetFetcher {
    fn default() -> Self {
        Self::new()
    }
}

/// Directory name kept from earlier releases, so assets they staged stay in
/// the directory this version uses.
const STAGING_DIR_NAME: &str = "webapp-staging";

fn default_staging_root() -> PathBuf {
    if let Some(root) = std::env::var_os("MESHY_DCC_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(root).join(STAGING_DIR_NAME);
    }
    dirs::cache_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("meshy-dcc")
        .join(STAGING_DIR_NAME)
}

fn write_receipt_atomic(path: &Path, receipt: &HandoffReceipt) -> Result<(), AssetFetchError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|err| AssetFetchError::Io(format!("create receipt temp file: {err}")))?;
    serde_json::to_writer_pretty(&mut tmp, receipt)
        .map_err(|err| AssetFetchError::Io(format!("serialize receipt: {err}")))?;
    tmp.persist(path)
        .map_err(|err| AssetFetchError::Io(format!("persist receipt: {}", err.error)))?;
    Ok(())
}

/// Safely extract a zip archive into `dest_dir`, defending against zip-slip,
/// symlinks, file count explosions, and decompression size bombs.
pub fn extract_zip_safely(
    archive_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
    max_entries: usize,
) -> Result<(), AssetFetchError> {
    fs::create_dir_all(dest_dir)
        .map_err(|err| AssetFetchError::Io(format!("create extract dir: {err}")))?;
    let canonical_root = fs::canonicalize(dest_dir)
        .map_err(|err| AssetFetchError::Io(format!("canonicalize extract dir: {err}")))?;

    let file = File::open(archive_path)
        .map_err(|err| AssetFetchError::Io(format!("open archive: {err}")))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|err| AssetFetchError::UnsafeArchive(format!("invalid zip archive: {err}")))?;

    if archive.len() > max_entries {
        return Err(AssetFetchError::UnsafeArchive(format!(
            "archive contains {} entries (limit {max_entries})",
            archive.len()
        )));
    }

    let mut total_written: u64 = 0;

    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|err| {
            AssetFetchError::UnsafeArchive(format!("failed to read archive entry {i}: {err}"))
        })?;

        let raw_name = entry
            .name()
            .map_err(|err| {
                AssetFetchError::UnsafeArchive(format!("invalid archive entry name at {i}: {err}"))
            })?
            .into_owned();
        if raw_name.contains('\0')
            || raw_name.starts_with('/')
            || raw_name.starts_with('\\')
            || raw_name.contains("..")
            || raw_name.contains(':')
        {
            return Err(AssetFetchError::UnsafeArchive(format!(
                "unsafe archive entry path: {raw_name}"
            )));
        }

        // Reject symlink entries (Unix mode S_IFLNK = 0o120000 or zip crate helper).
        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|mode| (mode & 0o170000) == 0o120000)
        {
            return Err(AssetFetchError::UnsafeArchive(format!(
                "symlink entry is not allowed: {raw_name}"
            )));
        }

        let Some(rel_path) = entry.enclosed_name() else {
            return Err(AssetFetchError::UnsafeArchive(format!(
                "entry escapes archive root: {raw_name}"
            )));
        };

        if !rel_path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            return Err(AssetFetchError::UnsafeArchive(format!(
                "entry contains non-normal path component: {raw_name}"
            )));
        }

        let out_path = canonical_root.join(&rel_path);

        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|err| AssetFetchError::Io(format!("create subdir: {err}")))?;
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| AssetFetchError::Io(format!("create parent dir: {err}")))?;
            let canonical_parent = fs::canonicalize(parent)
                .map_err(|err| AssetFetchError::Io(format!("canonicalize parent: {err}")))?;
            if !canonical_parent.starts_with(&canonical_root) {
                return Err(AssetFetchError::UnsafeArchive(format!(
                    "resolved parent escapes staging root: {raw_name}"
                )));
            }
        }

        // Pre-check declared uncompressed size before decompressing.
        if entry.size() > max_extracted_bytes.saturating_sub(total_written) {
            return Err(AssetFetchError::DecompressionBomb {
                limit_bytes: max_extracted_bytes,
            });
        }

        let remaining = max_extracted_bytes.saturating_sub(total_written);
        let mut out = File::create(&out_path)
            .map_err(|err| AssetFetchError::Io(format!("create extracted file: {err}")))?;
        let mut limited = entry.take(remaining.saturating_add(1));
        let copied = io::copy(&mut limited, &mut out)
            .map_err(|err| AssetFetchError::Io(format!("extract file bytes: {err}")))?;
        if copied > remaining {
            drop(out);
            let _ = fs::remove_file(&out_path);
            return Err(AssetFetchError::DecompressionBomb {
                limit_bytes: max_extracted_bytes,
            });
        }
        total_written = total_written.saturating_add(copied);
    }

    Ok(())
}

/// The one model file of `format` in `extracted_dir`, and the texture images
/// beside it. Core does not pick a main file among several models.
fn locate_extracted_assets(
    extracted_dir: &Path,
    format: &str,
) -> Result<(PathBuf, Vec<PathBuf>, String), AssetFetchError> {
    let mut files = Vec::new();
    collect_files(extracted_dir, &mut files)?;
    files.sort();
    let has_extension = |path: &Path, extensions: &[&str]| {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| extensions.iter().any(|want| want.eq_ignore_ascii_case(ext)))
    };
    let models: Vec<&PathBuf> = files
        .iter()
        .filter(|path| has_extension(path, &[format]))
        .collect();
    let [primary] = models.as_slice() else {
        return Err(AssetFetchError::AssetFormatMismatch(format!(
            "the archive holds {} .{format} files",
            models.len()
        )));
    };
    let textures = files
        .iter()
        .filter(|path| has_extension(path, TEXTURE_EXTENSIONS))
        .cloned()
        .collect();
    Ok(((*primary).clone(), textures, format.to_string()))
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), AssetFetchError> {
    let entries = fs::read_dir(dir)
        .map_err(|err| AssetFetchError::Io(format!("read extracted dir: {err}")))?;
    for entry in entries {
        let entry = entry.map_err(|err| AssetFetchError::Io(err.to_string()))?;
        let path = entry.path();
        let meta =
            fs::symlink_metadata(&path).map_err(|err| AssetFetchError::Io(err.to_string()))?;
        if meta.file_type().is_symlink() {
            return Err(AssetFetchError::UnsafeArchive(
                "extracted tree contains symlink".to_string(),
            ));
        }
        if meta.is_dir() {
            collect_files(&path, out)?;
        } else if meta.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn sanitize_filename_component(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::http::header;
    use axum::response::Redirect;
    use axum::routing::get;
    use serde_json::Value;
    use sha2::{Digest, Sha256};

    use super::{AssetFetchError, AssetFetcher, extract_zip_safely, resolved_address_allowed};

    #[test]
    fn tun_fake_addresses_pass_only_as_resolved_names() {
        for allowed in [
            "198.18.0.1",
            "198.19.255.254",
            "::ffff:198.18.3.4",
            "198.17.255.255",
            "198.20.0.1",
        ] {
            assert!(
                resolved_address_allowed(allowed.parse().unwrap()),
                "{allowed}"
            );
        }
        for refused in [
            "10.0.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "198.51.100.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(
                !resolved_address_allowed(refused.parse().unwrap()),
                "{refused}"
            );
        }
        // Written in the URL, a fake address is still refused.
        let fetcher = AssetFetcher::new();
        assert!(matches!(
            fetcher.validate_url("https://198.18.0.1/m.glb"),
            Err(AssetFetchError::DisallowedUrl(_))
        ));
    }

    /// Fetching the same URL again may help only after a network failure or
    /// a CDN server error, timeout or rate limit. Either way the job may be
    /// retried, and the message names the status.
    #[test]
    fn only_network_failures_and_cdn_server_errors_are_transient() {
        use reqwest::StatusCode;
        for (status, transient) in [
            (StatusCode::INTERNAL_SERVER_ERROR, true),
            (StatusCode::BAD_GATEWAY, true),
            (StatusCode::SERVICE_UNAVAILABLE, true),
            (StatusCode::GATEWAY_TIMEOUT, true),
            (StatusCode::REQUEST_TIMEOUT, true),
            (StatusCode::TOO_MANY_REQUESTS, true),
            (StatusCode::FORBIDDEN, false),
            (StatusCode::NOT_FOUND, false),
            (StatusCode::GONE, false),
        ] {
            let error = AssetFetchError::CdnStatus {
                status,
                retry_after: None,
            };
            assert_eq!(error.is_transient(), transient, "{status}");
            assert!(error.is_retryable(), "{status}");
            assert_eq!(error.error_code(), "download_failed");
            assert_eq!(
                error.to_string(),
                format!("asset download failed: CDN returned HTTP {status}")
            );
        }
        assert!(AssetFetchError::DownloadFailed("connection reset".into()).is_transient());
        assert!(!AssetFetchError::FileTooLarge { limit_bytes: 1 }.is_transient());
    }

    #[tokio::test]
    async fn a_proxied_download_leaves_the_name_to_the_proxy() {
        let (proxy, seen) = crate::proxy::tests::mock_proxy("unused").await;
        let address = format!("http://{proxy}");
        let settings = crate::proxy::ProxySettings::from_vars(|name| {
            (name == "HTTPS_PROXY").then(|| address.clone())
        })
        .unwrap();
        let staging = tempfile::tempdir().unwrap();
        // `.test` names never resolve: only the proxy can reach this host.
        let fetcher = AssetFetcher::through_proxy_for_test(
            vec!["model.meshy.test".to_string()],
            settings,
            staging.path().to_path_buf(),
        );

        let err = fetcher
            .fetch_and_stage("https://model.meshy.test/m.glb", "req-1", "glb", None, None)
            .await
            .expect_err("the mock proxy refuses the tunnel");
        assert!(matches!(err, AssetFetchError::DownloadFailed(_)), "{err:?}");
        assert!(!err.to_string().contains("DNS"), "{err:?}");
        let heads = seen.lock().clone();
        assert!(
            heads
                .iter()
                .any(|head| head.starts_with("CONNECT model.meshy.test:443 HTTP/1.1\r\n")),
            "{heads:?}"
        );

        // The allowlist still applies through the proxy.
        assert!(matches!(
            fetcher
                .fetch_and_stage("https://evil.example/m.glb", "req-2", "glb", None, None)
                .await,
            Err(AssetFetchError::DisallowedUrl(_))
        ));
        assert_eq!(seen.lock().len(), heads.len());
    }

    async fn spawn_axum(router: Router) -> (u16, tokio::sync::oneshot::Sender<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
        });
        (port, tx)
    }

    #[tokio::test]
    async fn asset_fetcher_rejects_disallowed_urls_ssrf_redirects_oversized_and_zip_slip() {
        let prod_fetcher = AssetFetcher::new();

        // Non-allowlisted hosts, http://, local paths, userinfo must be rejected.
        for bad_url in [
            "http://assets.meshy.ai/model.glb",
            "https://evil.example/model.glb",
            "https://assets.meshy.ai.evil.example/model.glb",
            "https://127.0.0.1/model.glb",
            "https://169.254.169.254/latest/meta-data/",
            "https://user:pass@assets.meshy.ai/model.glb",
            "file:///etc/passwd",
            "/etc/passwd",
            "C:\\Windows\\System32\\cmd.exe",
        ] {
            assert!(
                prod_fetcher.validate_url(bad_url).is_err(),
                "expected prod AssetFetcher to reject {bad_url}"
            );
        }

        // Valid Meshy CDN URLs are accepted by URL validation.
        for good_url in [
            "https://assets.meshy.ai/task/model.glb?Expires=9999",
            "https://cdn.meshy.ai/models/hero.fbx",
            "https://assets.meshy.cn/models/hero.glb",
            "https://cdn.meshy.cn/models/hero.zip",
        ] {
            assert!(
                prod_fetcher.validate_url(good_url).is_ok(),
                "expected prod AssetFetcher to accept {good_url}"
            );
        }

        // Mock CDN server on port A + forbidden internal target on port B.
        let secret_hits = Arc::new(AtomicUsize::new(0));
        let secret_hits_clone = secret_hits.clone();
        let (forbidden_port, _stop_forbidden) = spawn_axum(Router::new().route(
            "/secret",
            get(move || {
                let hits = secret_hits_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "secret-metadata"
                }
            }),
        ))
        .await;

        let payload_bytes = b"glTF\x02\x00\x00\x00mock-glb-binary-payload".to_vec();
        let expected_hash = {
            let mut h = Sha256::new();
            h.update(&payload_bytes);
            h.finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let payload_for_route = payload_bytes.clone();
        let oversized_payload = vec![b'X'; 4096];

        let (cdn_port, _stop_cdn) = spawn_axum(
            Router::new()
                .route(
                    "/good.glb",
                    get(move |headers: axum::http::HeaderMap| {
                        let data = payload_for_route.clone();
                        async move {
                            assert!(
                                headers.get(header::AUTHORIZATION).is_none(),
                                "AssetFetcher must never send Authorization header"
                            );
                            assert!(
                                headers.get(header::COOKIE).is_none(),
                                "AssetFetcher must never send Cookie header"
                            );
                            data
                        }
                    }),
                )
                .route(
                    "/oversized.glb",
                    get(move || {
                        let data = oversized_payload.clone();
                        async move { data }
                    }),
                )
                .route(
                    "/ssrf-redirect",
                    get(move || async move {
                        Redirect::temporary(&format!("http://127.0.0.1:{forbidden_port}/secret"))
                    }),
                )
                .route(
                    "/evil-host-redirect",
                    get(|| async { Redirect::temporary("https://evil.example/payload.glb") }),
                ),
        )
        .await;

        let staging = tempfile::tempdir().unwrap();
        // Allow ONLY `127.0.0.1` on `cdn_port`, with a 1024-byte cap so `/oversized.glb` trips the cap.
        let fetcher = AssetFetcher::for_loopback_test(
            vec!["127.0.0.1".to_string()],
            Some(vec![cdn_port]),
            staging.path().to_path_buf(),
            1024,
            2048,
        );

        // Valid download streams, verifies SHA-256, and writes handoff-receipt.json.
        let staged = fetcher
            .fetch_and_stage(
                &format!("http://127.0.0.1:{cdn_port}/good.glb"),
                "req-hash-test",
                "glb",
                Some("hero_mesh"),
                None,
            )
            .await
            .expect("valid asset download should succeed");
        assert_eq!(staged.sha256, expected_hash);
        assert_eq!(staged.bytes, payload_bytes.len() as u64);
        assert!(staged.primary_file.is_file());
        assert!(staged.receipt_path.is_file());
        let receipt: Value =
            serde_json::from_slice(&std::fs::read(&staged.receipt_path).unwrap()).unwrap();
        assert_eq!(receipt["sha256"], expected_hash);
        assert_eq!(receipt["request_id"], "req-hash-test");
        assert_eq!(receipt["format"], "glb");

        // SSRF redirect to another localhost port MUST be blocked before connecting.
        let ssrf_err = fetcher
            .fetch_and_stage(
                &format!("http://127.0.0.1:{cdn_port}/ssrf-redirect"),
                "req-ssrf",
                "glb",
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(ssrf_err, AssetFetchError::BlockedRedirect(_)),
            "expected BlockedRedirect, got {ssrf_err:?}"
        );
        assert_eq!(secret_hits.load(Ordering::SeqCst), 0);

        // Redirect to non-allowlisted external host MUST be blocked.
        let ext_err = fetcher
            .fetch_and_stage(
                &format!("http://127.0.0.1:{cdn_port}/evil-host-redirect"),
                "req-ext",
                "glb",
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(ext_err, AssetFetchError::BlockedRedirect(_)),
            "expected BlockedRedirect, got {ext_err:?}"
        );

        // Oversized asset MUST be rejected.
        let size_err = fetcher
            .fetch_and_stage(
                &format!("http://127.0.0.1:{cdn_port}/oversized.glb"),
                "req-big",
                "glb",
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(size_err, AssetFetchError::FileTooLarge { .. }),
            "expected FileTooLarge, got {size_err:?}"
        );

        // Zip-slip archive rejection (both `../escape` and symlink entry and decompression bomb).
        let zip_dir = tempfile::tempdir().unwrap();

        // Path traversal (`../evil.txt`)
        let traversal_zip = zip_dir.path().join("traversal.zip");
        {
            let file = std::fs::File::create(&traversal_zip).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .start_file("../escape.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"pwned").unwrap();
            writer.finish().unwrap();
        }
        let err =
            extract_zip_safely(&traversal_zip, &zip_dir.path().join("out1"), 4096, 64).unwrap_err();
        assert!(
            matches!(err, AssetFetchError::UnsafeArchive(_)),
            "got {err:?}"
        );

        // Symlink entry
        let symlink_zip = zip_dir.path().join("symlink.zip");
        {
            let file = std::fs::File::create(&symlink_zip).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .add_symlink(
                    "link.glb",
                    "/etc/passwd",
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            writer.finish().unwrap();
        }
        let err =
            extract_zip_safely(&symlink_zip, &zip_dir.path().join("out2"), 4096, 64).unwrap_err();
        assert!(
            matches!(err, AssetFetchError::UnsafeArchive(_)),
            "got {err:?}"
        );

        // Decompression size bomb (exceeds max_extracted_bytes)
        let bomb_zip = zip_dir.path().join("bomb.zip");
        {
            let file = std::fs::File::create(&bomb_zip).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("huge.glb", opts).unwrap();
            writer.write_all(&vec![0u8; 8192]).unwrap();
            writer.finish().unwrap();
        }
        let err = extract_zip_safely(&bomb_zip, &zip_dir.path().join("out3"), 512, 64).unwrap_err();
        assert!(
            matches!(err, AssetFetchError::DecompressionBomb { .. }),
            "got {err:?}"
        );
    }

    /// A fetch dropped while it unpacks a zip (a cancelled import) leaves no
    /// staging directory once the unpacking stops: the files unpacked after
    /// the drop go too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetch_dropped_while_it_unpacks_leaves_no_files() {
        // Many entries: unpacking takes a while and creates files as it goes.
        let mut pack = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut pack));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            writer.start_file("model.glb", opts).unwrap();
            writer.write_all(b"glTF\x02\x00\x00\x00model").unwrap();
            for n in 0..1000 {
                writer
                    .start_file(format!("textures/t{n:04}.png"), opts)
                    .unwrap();
                writer.write_all(&[7u8; 4096]).unwrap();
            }
            writer.finish().unwrap();
        }
        let (port, _stop) = spawn_axum(Router::new().route(
            "/pack.zip",
            get(move || {
                let pack = pack.clone();
                async move { pack }
            }),
        ))
        .await;
        let staging = tempfile::tempdir().unwrap();
        let fetcher = AssetFetcher::for_loopback_test(
            vec!["127.0.0.1".to_string()],
            Some(vec![port]),
            staging.path().to_path_buf(),
            64 * 1024 * 1024,
            128 * 1024 * 1024,
        );
        let url = format!("http://127.0.0.1:{port}/pack.zip");
        let fetch = tokio::spawn(async move {
            fetcher
                .fetch_and_stage(&url, "req-dropped", "glb", None, None)
                .await
        });

        let entries = |dir: &std::path::Path| -> Vec<std::path::PathBuf> {
            std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .collect()
        };
        let waiting = std::time::Instant::now();
        while !entries(staging.path())
            .iter()
            .any(|dir| dir.join("extracted").exists())
        {
            assert!(
                waiting.elapsed() < std::time::Duration::from_secs(10),
                "never unpacked"
            );
            tokio::task::yield_now().await;
        }
        fetch.abort();
        assert!(fetch.await.unwrap_err().is_cancelled());

        let waiting = std::time::Instant::now();
        while !entries(staging.path()).is_empty() {
            assert!(
                waiting.elapsed() < std::time::Duration::from_secs(10),
                "left behind: {:?}",
                entries(staging.path())
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(entries(staging.path()).is_empty());
    }
}
