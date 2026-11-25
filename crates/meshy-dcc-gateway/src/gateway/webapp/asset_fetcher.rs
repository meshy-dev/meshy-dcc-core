//! Controlled asset fetcher for `/webapp/v1/import`.
//!
//! Security properties:
//! - Strict HTTPS allowlist (`assets.meshy.ai`, `cdn.meshy.ai`, `assets.meshy.cn`,
//!   `cdn.meshy.cn`), with no wildcards and no userinfo.
//! - Custom redirect policy that rejects redirects to non-allowlisted hosts or
//!   private/loopback/link-local IP addresses (SSRF protection).
//! - DNS resolution pre-check rejecting private/loopback/link-local targets.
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

use super::traits::StagedAsset;

/// Default maximum asset download size (1 GiB).
pub const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 1024 * 1024 * 1024;

/// Maximum redirect hops permitted during an asset download.
const MAX_REDIRECT_HOPS: usize = 5;

/// Maximum files permitted inside a single zip archive.
const MAX_ZIP_ENTRIES: usize = 1024;

/// Environment variable specifying additional exact HTTPS asset hostnames
/// (comma-separated, no wildcards, no IP literals) for local/development testing.
pub const ALLOWED_ASSET_HOSTS_ENV: &str = "MESHY_DCC_ALLOWED_ASSET_HOSTS";

/// Default allowlisted HTTPS CDN hosts for Meshy assets.
pub const DEFAULT_ALLOWED_ASSET_HOSTS: &[&str] = &[
    "assets.meshy.ai",
    "cdn.meshy.ai",
    "assets.meshy.cn",
    "cdn.meshy.cn",
];

const MODEL_EXTENSIONS: &[&str] = &["glb", "gltf", "fbx", "obj", "usdz", "usd", "stl", "ply", "3mf"];
const TEXTURE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "tga", "exr", "webp", "bmp", "tif", "tiff"];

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
    #[error("unsafe archive rejected: {0}")]
    UnsafeArchive(String),
    #[error("archive exceeded decompression size limit ({limit_bytes} bytes)")]
    DecompressionBomb { limit_bytes: u64 },
    #[error("staging I/O failed: {0}")]
    Io(String),
}

impl AssetFetchError {
    #[must_use]
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidUrl(_) | Self::DisallowedUrl(_) => "invalid_url",
            Self::BlockedRedirect(_) => "blocked_redirect",
            Self::FileTooLarge { .. } => "file_too_large",
            Self::DownloadFailed(_) => "download_failed",
            Self::UnsafeArchive(_) => "unsafe_archive",
            Self::DecompressionBomb { .. } => "decompression_bomb",
            Self::Io(_) => "staging_io_error",
        }
    }

    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::DownloadFailed(_))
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
            allowed_hosts: DEFAULT_ALLOWED_ASSET_HOSTS
                .iter()
                .map(|h| (*h).to_string())
                .collect(),
            allow_http: false,
            allow_private_ips: false,
            allowed_ports: None,
        }
    }
}

impl AssetUrlPolicy {
    /// Construct the default policy, appending any exact validated hostnames
    /// from [`ALLOWED_ASSET_HOSTS_ENV`].
    #[must_use]
    pub fn from_env() -> Self {
        let mut policy = Self::default();
        if let Ok(raw) = std::env::var(ALLOWED_ASSET_HOSTS_ENV) {
            for host in parse_extra_asset_hosts(&raw) {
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
            return Err(AssetFetchError::InvalidUrl("URL is missing a host".to_string()));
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
        let parsed = Url::parse(trimmed)
            .map_err(|err| AssetFetchError::InvalidUrl(err.to_string()))?;
        self.validate_parsed_url(&parsed)?;
        Ok(parsed)
    }
}

fn parse_extra_asset_hosts(raw: &str) -> Vec<String> {
    raw.split(',')
        .filter_map(|entry| normalize_exact_asset_host(entry))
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
        || trimmed.parse::<IpAddr>().is_ok()
    {
        return None;
    }
    let valid_labels = trimmed.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    });
    if valid_labels { Some(trimmed) } else { None }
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
pub(crate) fn is_non_global_ip(ip: IpAddr) -> bool {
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

/// Controlled downloader and safe archive stager for `/webapp/v1/import`.
#[derive(Clone)]
pub struct AssetFetcher {
    policy: Arc<AssetUrlPolicy>,
    client: reqwest::Client,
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
    #[cfg(test)]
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
        Self::with_policy(policy, staging_root, max_download_bytes, max_extracted_bytes)
    }

    fn with_policy(
        policy: AssetUrlPolicy,
        staging_root: PathBuf,
        default_max_bytes: u64,
        max_extracted_bytes: u64,
    ) -> Self {
        let policy = Arc::new(policy);
        let redirect_policy_cfg = policy.clone();
        let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_REDIRECT_HOPS {
                return attempt.error(io::Error::other(format!(
                    "redirect limit ({MAX_REDIRECT_HOPS}) exceeded"
                )));
            }
            if let Err(err) = redirect_policy_cfg.validate_parsed_url(attempt.url()) {
                return attempt.error(io::Error::other(format!(
                    "redirect target blocked: {err}"
                )));
            }
            attempt.follow()
        });

        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .redirect(redirect_policy)
            .user_agent(format!("meshy-dcc-gateway/{}", env!("CARGO_PKG_VERSION")));
        if policy.allow_private_ips {
            builder = builder.no_proxy();
        }
        let client = builder.build().unwrap_or_else(|_| reqwest::Client::new());

        Self {
            policy,
            client,
            staging_root,
            default_max_bytes,
            max_extracted_bytes,
        }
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
        if !self.policy.allow_private_ips {
            self.verify_dns_targets_public(&url).await?;
        }

        let effective_cap = match adapter_max_file_size_mb {
            Some(mb) if mb > 0 => self
                .default_max_bytes
                .min(mb.saturating_mul(1024 * 1024)),
            _ => self.default_max_bytes,
        };

        // Never attach Authorization or Cookie headers to signed CDN URLs.
        let response = self
            .client
            .get(url.clone())
            .send()
            .await
            .map_err(|err| {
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
            return Err(AssetFetchError::DownloadFailed(format!(
                "CDN returned HTTP {}",
                response.status()
            )));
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
        let is_zip = normalized_format == "zip"
            || url.path().to_ascii_lowercase().ends_with(".zip")
            || magic_prefix.as_slice() == b"PK\x03\x04";

        let (primary_file, texture_dir, effective_format) = if is_zip {
            let extracted_dir = staging_dir.join("extracted");
            let max_uncompressed = self
                .max_extracted_bytes
                .min(effective_cap.saturating_mul(2).max(effective_cap));
            let archive_path = temp_path.clone();
            let extracted_dir_clone = extracted_dir.clone();
            let requested_fmt = normalized_format.clone();
            let extract_res = tokio::task::spawn_blocking(move || {
                extract_zip_safely(
                    &archive_path,
                    &extracted_dir_clone,
                    max_uncompressed,
                    MAX_ZIP_ENTRIES,
                )?;
                locate_extracted_assets(&extracted_dir_clone, &requested_fmt)
            })
            .await
            .map_err(|err| AssetFetchError::Io(format!("extract task failed: {err}")))?;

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
            (final_path, None, ext)
        };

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

        Ok(StagedAsset {
            staging_dir,
            primary_file,
            texture_dir,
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
        let addrs = tokio::net::lookup_host((host, port))
            .await
            .map_err(|err| AssetFetchError::DownloadFailed(format!("DNS resolution failed: {err}")))?;
        let mut saw_any = false;
        for addr in addrs {
            saw_any = true;
            if is_non_global_ip(addr.ip()) {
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

fn default_staging_root() -> PathBuf {
    if let Some(root) = std::env::var_os("MESHY_DCC_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(root).join("webapp-staging");
    }
    dirs::cache_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("meshy-dcc")
        .join("webapp-staging")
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

fn locate_extracted_assets(
    extracted_dir: &Path,
    requested_format: &str,
) -> Result<(PathBuf, Option<PathBuf>, String), AssetFetchError> {
    let mut files = Vec::new();
    collect_files(extracted_dir, &mut files)?;
    files.sort();

    let preferred_ext = if requested_format != "zip" && !requested_format.is_empty() {
        Some(requested_format.to_ascii_lowercase())
    } else {
        None
    };

    let mut primary: Option<(PathBuf, String)> = None;
    if let Some(ref ext) = preferred_ext {
        for path in &files {
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case(ext))
            {
                primary = Some((path.clone(), ext.clone()));
                break;
            }
        }
    }

    if primary.is_none() {
        'outer: for candidate_ext in MODEL_EXTENSIONS {
            for path in &files {
                if path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case(candidate_ext))
                {
                    primary = Some((path.clone(), (*candidate_ext).to_string()));
                    break 'outer;
                }
            }
        }
    }

    let Some((primary_file, effective_format)) = primary else {
        return Err(AssetFetchError::UnsafeArchive(
            "archive did not contain a supported 3D model file".to_string(),
        ));
    };

    let texture_dir = files
        .iter()
        .find(|path| {
            path.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    TEXTURE_EXTENSIONS
                        .iter()
                        .any(|tex| tex.eq_ignore_ascii_case(ext))
                })
        })
        .and_then(|p| p.parent().map(Path::to_path_buf));

    Ok((primary_file, texture_dir, effective_format))
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), AssetFetchError> {
    let entries = fs::read_dir(dir)
        .map_err(|err| AssetFetchError::Io(format!("read extracted dir: {err}")))?;
    for entry in entries {
        let entry = entry.map_err(|err| AssetFetchError::Io(err.to_string()))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| AssetFetchError::Io(err.to_string()))?;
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

pub(crate) fn sanitize_filename_component(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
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
    use super::parse_extra_asset_hosts;

    #[test]
    fn extra_asset_hosts_accept_exact_dns_and_reject_wildcards_or_ips() {
        let parsed = parse_extra_asset_hosts(
            " assets.example.test , CDN.EXAMPLE.TEST. , *.example.test , 127.0.0.1 , https://bad.example.test , localhost , bad:443 , user@host.test ",
        );
        assert_eq!(parsed, vec!["assets.example.test", "cdn.example.test"]);
    }
}
