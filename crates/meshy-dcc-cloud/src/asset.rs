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

use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use meshy_dcc_models::asset_staging::{
    self, AssetStagingError, MAX_ZIP_ENTRIES, MODEL_PATH_BUDGET, StagingCleanup, UNPACK_DIR_NAME,
    ZIP_CONTAINER_FORMATS, create_staging_dir, default_staging_root, fit_model_name,
    fit_unpacked_model, hex_encode, locate_extracted_assets, sanitize_filename_component,
    write_receipt_atomic,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::profile::{CDN_ALLOWED_HOSTS, ENV_ALLOWED_ASSET_HOSTS, extra_asset_hosts};
use crate::proxy::ProxySettings;

pub use meshy_dcc_models::asset_staging::{HandoffReceipt, STAGING_MARKER, StagedAsset};

/// Default maximum asset download size (1 GiB).
pub const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = asset_staging::DEFAULT_MAX_ASSET_BYTES;

/// Maximum redirect hops permitted during an asset download.
const MAX_REDIRECT_HOPS: usize = 5;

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

impl From<AssetStagingError> for AssetFetchError {
    fn from(err: AssetStagingError) -> Self {
        match err {
            AssetStagingError::FileTooLarge { limit_bytes } => Self::FileTooLarge { limit_bytes },
            AssetStagingError::UnsafeArchive(msg) => Self::UnsafeArchive(msg),
            AssetStagingError::DecompressionBomb { limit_bytes } => {
                Self::DecompressionBomb { limit_bytes }
            }
            AssetStagingError::Io(msg) => Self::Io(msg),
            AssetStagingError::AssetFormatMismatch(msg) => Self::AssetFormatMismatch(msg),
        }
    }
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
    model_path_budget: Option<usize>,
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
            model_path_budget: MODEL_PATH_BUDGET,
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

        let (staging_dir, mut cleanup) = create_staging_dir(&self.staging_root)?;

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

        let (primary_file, model_name, texture_files, effective_format) = if is_zip {
            let extracted_dir = staging_dir.join(UNPACK_DIR_NAME);
            let max_uncompressed = self
                .max_extracted_bytes
                .min(effective_cap.saturating_mul(2).max(effective_cap));
            let archive_path = temp_path.clone();
            let model_path_budget = self.model_path_budget;
            let requested_fmt = normalized_format.clone();
            // The unpacking holds the cleanup while it runs. Dropping this
            // fetch (a cancelled import) does not stop it, so the staging
            // directory is removed once it no longer writes there.
            let unpacking_cleanup = std::mem::replace(&mut cleanup, StagingCleanup::empty());
            let (extract_res, returned_cleanup) = tokio::task::spawn_blocking(move || {
                let found = extract_zip_safely(
                    &archive_path,
                    &extracted_dir,
                    max_uncompressed,
                    MAX_ZIP_ENTRIES,
                    model_path_budget.filter(|_| requested_fmt == "fbx"),
                )
                .and_then(|()| {
                    let (model, textures, format) =
                        locate_extracted_assets(&extracted_dir, &requested_fmt)?;
                    let (model, name) = fit_unpacked_model(model, model_path_budget)?;
                    Ok((model, name, textures, format))
                });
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
            let model_name = format!("{stem}.{ext}");
            let final_path = staging_dir.join(fit_model_name(
                &staging_dir,
                &model_name,
                self.model_path_budget,
            ));
            fs::rename(&temp_path, &final_path)
                .map_err(|err| AssetFetchError::Io(format!("finalize staged file: {err}")))?;
            (final_path, model_name, Vec::new(), ext)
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
            model_name,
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

/// Safely extract a zip archive into `dest_dir`, defending against zip-slip,
/// symlinks, file count explosions, and decompression size bombs.
pub fn extract_zip_safely(
    archive_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
    max_entries: usize,
    fbx_budget: Option<usize>,
) -> Result<(), AssetFetchError> {
    asset_staging::extract_zip_safely(
        archive_path,
        dest_dir,
        max_extracted_bytes,
        max_entries,
        fbx_budget,
    )
    .map_err(Into::into)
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

    use super::{
        AssetFetchError, AssetFetcher, StagedAsset, UNPACK_DIR_NAME, extract_zip_safely,
        resolved_address_allowed,
    };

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
        let err = extract_zip_safely(&traversal_zip, &zip_dir.path().join("out1"), 4096, 64, None)
            .unwrap_err();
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
        let err = extract_zip_safely(&symlink_zip, &zip_dir.path().join("out2"), 4096, 64, None)
            .unwrap_err();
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
        let err =
            extract_zip_safely(&bomb_zip, &zip_dir.path().join("out3"), 512, 64, None).unwrap_err();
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
            .any(|dir| dir.join(UNPACK_DIR_NAME).exists())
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

    /// Serve `body` at `/model` and stage it as an FBX called `name`, with
    /// the path budget `budget` gives for the staging root's length.
    async fn stage_fbx(
        body: Vec<u8>,
        name: &str,
        budget: impl Fn(usize) -> usize,
    ) -> (tempfile::TempDir, StagedAsset) {
        let (port, _stop) = spawn_axum(Router::new().route(
            "/model",
            get(move || {
                let body = body.clone();
                async move { body }
            }),
        ))
        .await;
        let root = tempfile::tempdir().unwrap();
        let mut fetcher = AssetFetcher::for_loopback_test(
            vec!["127.0.0.1".to_string()],
            Some(vec![port]),
            root.path().to_path_buf(),
            1024 * 1024,
            2 * 1024 * 1024,
        );
        fetcher.model_path_budget = Some(budget(units(&root.path().to_string_lossy())));
        let staged = fetcher
            .fetch_and_stage(
                &format!("http://127.0.0.1:{port}/model"),
                "0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9",
                "fbx",
                Some(name),
                None,
            )
            .await
            .unwrap();
        (root, staged)
    }

    fn units(text: &str) -> usize {
        text.encode_utf16().count()
    }

    /// Under the default staging root of a Windows user with a 20-character
    /// name, a downloaded model's path with `.fbm\` and a 64-character texture
    /// name stays within 240. A name is shortened only when it has to be.
    #[tokio::test]
    async fn a_downloaded_model_has_a_short_path() {
        let windows_root =
            r"C:\Users\ABCDEFGHIJKLMNOPQRST\AppData\Local\meshy-dcc\webapp-staging".len();
        for (name, kept_in_zip, kept_alone) in [
            ("Knight_1".repeat(7), true, true),
            ("Knight_1".repeat(11), false, true),
            ("Knight_1".repeat(15), false, true),
            ("机甲战士".repeat(14), true, true),
            ("机甲战士Knight_1".repeat(10), false, true),
            // Two UTF-16 units a character.
            ("𠮷".repeat(56), false, false),
        ] {
            let mut pack = Vec::new();
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut pack));
            let options = zip::write::SimpleFileOptions::default();
            for (file, content) in [
                (format!("{name}/{name}.fbx"), &b"fbx-model"[..]),
                (format!("{name}/textures/base_color.png"), b"base"),
            ] {
                writer.start_file(file, options).unwrap();
                writer.write_all(content).unwrap();
            }
            writer.finish().unwrap();

            for (body, zipped) in [(b"fbx-model".to_vec(), false), (pack, true)] {
                let (root, staged) =
                    stage_fbx(body, &name, |root| 240 - 69 - windows_root + root).await;
                let below = staged.primary_file.strip_prefix(root.path()).unwrap();
                let length = windows_root + 1 + units(&below.to_string_lossy()) + 69;
                assert!(length <= 240, "{length}: {}", below.display());
                assert_eq!(std::fs::read(&staged.primary_file).unwrap(), b"fbx-model");
                // A file of its own is named after the request, up to 64 characters.
                let full: String = name.chars().take(if zipped { 200 } else { 64 }).collect();
                assert_eq!(staged.model_name, format!("{full}.fbx"));
                let kept = if zipped { kept_in_zip } else { kept_alone };
                assert_eq!(
                    staged.primary_file.file_name().unwrap().to_str() == Some(&staged.model_name),
                    kept
                );
                let beside = staged.primary_file.with_file_name("textures");
                assert_eq!(beside.join("base_color.png").is_file(), zipped);
                let receipt: Value =
                    serde_json::from_slice(&std::fs::read(&staged.receipt_path).unwrap()).unwrap();
                assert_eq!(
                    receipt["request_id"],
                    "0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9"
                );
            }
        }
    }

    /// In a data directory too deep for any name, the model is staged whole
    /// and a warning, without its path or name, says what to change.
    #[tokio::test]
    async fn a_model_that_cannot_fit_is_staged_with_a_warning() {
        let (logs, guard) = crate::test_logs::Logs::capture();
        let (root, staged) =
            stage_fbx(b"fbx-model".to_vec(), &"Knight".repeat(9), |root| root).await;
        drop(guard);
        assert_eq!(std::fs::read(&staged.primary_file).unwrap(), b"fbx-model");
        let logs = logs.text();
        let warning = logs.lines().find(|line| line.contains("WARN")).unwrap();
        assert!(warning.contains("MESHY_DCC_DATA_DIR"), "{warning}");
        let length = units(&staged.primary_file.to_string_lossy());
        assert!(warning.contains(&format!("length={length} ")), "{warning}");
        assert!(!warning.contains("Knight"), "{warning}");
        assert!(
            !warning.contains(root.path().to_str().unwrap()),
            "{warning}"
        );
    }
}
