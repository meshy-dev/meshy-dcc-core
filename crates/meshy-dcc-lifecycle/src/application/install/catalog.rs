//! Refresh a signed catalog independently of the CLI release lifecycle.

mod current;

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(feature = "attestation")]
use meshy_dcc_attestation::{GitHubAttestationPolicy, verify_attested_bytes};
use meshy_dcc_catalog::CatalogEntry;
#[cfg(feature = "attestation")]
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::domain::install_catalog::{CatalogProvenance, CatalogSource};

const MAX_BYTES: usize = 4 * 1024 * 1024;
#[cfg(feature = "attestation")]
const MAX_LIFETIME: u64 = 7 * 24 * 60 * 60;

#[derive(Debug, Clone)]
pub(super) struct ResolvedCatalog {
    pub entries: Vec<CatalogEntry>,
    pub provenance: CatalogProvenance,
}

impl ResolvedCatalog {
    fn bundled() -> Result<Self, meshy_dcc_catalog::CatalogError> {
        Ok(Self {
            entries: meshy_dcc_catalog::load_from_str(super::BUNDLED_CATALOG)?,
            provenance: CatalogProvenance {
                sha256: Some(bundled_sha256()),
                ..CatalogProvenance::local(CatalogSource::Bundled)
            },
        })
    }
}

/// Digest of the bundled catalog.
pub(super) fn bundled_sha256() -> String {
    Sha256::digest(super::BUNDLED_CATALOG.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(feature = "attestation")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    catalog: String,
    attestation: serde_json::Value,
}

#[cfg(feature = "attestation")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    schema_version: u8,
    source_revision: String,
    issued_at: u64,
    expires_at: u64,
    entries: Vec<CatalogEntry>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum RefreshError {
    #[error("official installation catalog is unavailable")]
    Unavailable,
    #[cfg(not(feature = "attestation"))]
    #[error("signed install catalog verification is unavailable in this build")]
    VerifierUnavailable,
    #[error("installation catalog rejected: {0}")]
    Invalid(String),
    #[error("installation catalog cache could not be persisted")]
    CacheWrite,
}

fn invalid(message: impl ToString) -> RefreshError {
    RefreshError::Invalid(message.to_string())
}

impl super::InstallService {
    /// Observe the authenticated local snapshot without network or cache writes.
    /// An absent cache falls back to bundled metadata; rejected cache bytes do not.
    pub fn cached() -> Self {
        let mut service = Self::bundled();
        service.require_fresh_catalog = true;
        match resolve_cached() {
            Ok(snapshot) => service.catalog_snapshot = Some(snapshot),
            Err(error) => service.catalog_error = Some(error.to_string()),
        }
        service
    }

    /// Resolve once; discovery, planning, and execution share these exact bytes.
    pub async fn refreshed(offline: bool) -> Self {
        let mut service = Self::bundled();
        service.require_fresh_catalog = !offline;
        match resolve(offline).await {
            Ok(snapshot) => service.catalog_snapshot = Some(snapshot),
            Err(error) => service.catalog_error = Some(error.to_string()),
        }
        service
    }

    pub fn catalog_provenance(&self, requested_path: Option<&Path>) -> CatalogProvenance {
        self.load_catalog(requested_path)
            .map(|catalog| catalog.provenance)
            .unwrap_or_else(|_| CatalogProvenance::local(CatalogSource::Unavailable))
    }

    pub(super) fn load_entries(
        &self,
        requested_path: Option<&Path>,
    ) -> Result<Vec<CatalogEntry>, super::InstallError> {
        self.load_catalog(requested_path)
            .map(|catalog| catalog.entries)
    }

    /// The catalog with every entry narrowed to this machine's build.
    pub(super) fn load_catalog(
        &self,
        requested_path: Option<&Path>,
    ) -> Result<ResolvedCatalog, super::InstallError> {
        let mut catalog = self.load_catalog_for_any_platform(requested_path)?;
        let platform = current_platform();
        for entry in &mut catalog.entries {
            select_platform(entry, platform);
        }
        Ok(catalog)
    }

    pub(super) fn load_catalog_for_any_platform(
        &self,
        requested_path: Option<&Path>,
    ) -> Result<ResolvedCatalog, super::InstallError> {
        if let Some(path) = requested_path {
            return Ok(ResolvedCatalog {
                entries: load_file(path, true)?,
                provenance: CatalogProvenance::local(CatalogSource::Explicit),
            });
        }
        if let Some(error) = &self.catalog_error {
            return Err(super::InstallError::CatalogRefresh(error.clone()));
        }
        if let Some(snapshot) = &self.catalog_snapshot {
            return Ok(snapshot.clone());
        }
        // An absent default catalog, or one with no entries, means "use the
        // bundled one"; anything else is held to the signed feed's rules.
        if let Some(path) = self
            .default_catalog_path
            .as_deref()
            .filter(|path| !matches!(path.try_exists(), Ok(false)))
        {
            let entries = load_file(path, false)?;
            if !entries.is_empty() {
                return Ok(ResolvedCatalog {
                    entries,
                    provenance: CatalogProvenance::local(CatalogSource::Explicit),
                });
            }
        }
        ResolvedCatalog::bundled().map_err(Into::into)
    }
}

/// A catalog file on this machine, held to the signed catalog's entry rules.
/// One the operator named (`--catalog`, `MESHY_DCC_CATALOG_PATH`) may also
/// serve packages from a loopback HTTP server, for testing local builds.
fn load_file(
    path: &Path,
    operator_named: bool,
) -> Result<Vec<CatalogEntry>, meshy_dcc_catalog::CatalogError> {
    let entries = meshy_dcc_catalog::load_strict_from_file(path)?;
    check_entries(&entries, operator_named).map_err(meshy_dcc_catalog::CatalogError::Invalid)?;
    Ok(entries)
}

/// Package names are unique ignoring case, and every entry passes the schema;
/// `loopback_http` also admits package URLs on a loopback HTTP server.
fn check_entries(entries: &[CatalogEntry], loopback_http: bool) -> Result<(), String> {
    let mut names = HashSet::new();
    if entries
        .iter()
        .any(|entry| !names.insert(entry.name.to_lowercase()))
    {
        return Err("duplicate package names".into());
    }
    if loopback_http {
        meshy_dcc_catalog::validate_local_catalog_entries(entries)
    } else {
        meshy_dcc_catalog::validate_catalog_entries(entries)
    }
    .map_err(|error| error.to_string())
}

pub(super) fn current_platform() -> &'static str {
    meshy_dcc_updater::meshy_release::current_platform().unwrap_or("unsupported")
}

/// Use `platform`'s build of an entry; an entry without one for this
/// platform becomes `not_available` with the reason (an entry that is already
/// unavailable keeps its own reason).
pub(super) fn select_platform(entry: &mut CatalogEntry, platform: &str) {
    let Some(install) = entry.install.as_mut() else {
        return;
    };
    if let Err(reason) = install.select_platform(platform) {
        let unavailable = entry
            .policy
            .as_ref()
            .is_some_and(|policy| policy.installation == "not_available");
        if !unavailable {
            entry.policy = Some(meshy_dcc_catalog::CatalogPolicy {
                installation: "not_available".to_string(),
                reason: Some(reason),
            });
        }
    }
}

fn cache_path() -> Result<std::path::PathBuf, RefreshError> {
    Ok(match std::env::var_os("MESHY_DCC_INSTALL_CACHE") {
        Some(path) => std::path::PathBuf::from(path),
        None => dirs::cache_dir()
            .ok_or_else(|| invalid("cache directory is unavailable"))?
            .join("meshy-dcc/install-catalog-v1.json"),
    })
}

fn read_verified_cache(path: &Path, now: u64) -> Result<Option<ResolvedCatalog>, RefreshError> {
    // Authentication and rollback history remain mandatory even if the cached
    // payload has expired. A fresh remote payload may replace an expired one.
    read_cache(path)?
        .as_deref()
        .map(|bytes| verify(bytes, now, false))
        .transpose()
}

fn resolve_cached() -> Result<ResolvedCatalog, RefreshError> {
    let cached = match read_verified_cache(&cache_path()?, now_seconds()?) {
        Ok(cached) => cached,
        #[cfg(not(feature = "attestation"))]
        Err(RefreshError::VerifierUnavailable) => {
            tracing::warn!(
                "signed install catalog cache present, but attestation verification is not \
                 compiled into this build; falling back to bundled official catalog without \
                 consuming unverified cache bytes"
            );
            return ResolvedCatalog::bundled().map_err(invalid);
        }
        Err(error) => return Err(error),
    };
    cached_or_bundled(cached, now_seconds()?)
}

pub(super) async fn resolve(offline: bool) -> Result<ResolvedCatalog, RefreshError> {
    if offline {
        return resolve_cached();
    }
    let cache = cache_path()?;
    let cached = read_verified_cache(&cache, now_seconds()?)?;
    match download().await {
        Ok(bytes) => {
            let now = now_seconds()?;
            let remote = verify(&bytes, now, true)?;
            if let Some(previous) = &cached {
                reject_rollback(previous, &remote)?;
            }
            persist_verified(&cache, &bytes, &remote, now)?;
            return Ok(remote);
        }
        Err(RefreshError::Unavailable) => {}
        Err(error) => return Err(error),
    }
    cached_or_bundled(cached, now_seconds()?)
}

fn cached_or_bundled(
    cached: Option<ResolvedCatalog>,
    now: u64,
) -> Result<ResolvedCatalog, RefreshError> {
    if let Some(mut snapshot) = cached {
        if snapshot
            .provenance
            .expires_at
            .is_none_or(|expires| expires <= now)
        {
            return Err(invalid("cached catalog expired; reconnect to refresh"));
        }
        snapshot.provenance.source = CatalogSource::Cache;
        snapshot.provenance.latest_checked = false;
        return Ok(snapshot);
    }
    ResolvedCatalog::bundled().map_err(invalid)
}

pub(super) fn now_seconds() -> Result<u64, RefreshError> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(invalid)?
        .as_secs())
}

/// cdn.meshy.ai, then cdn.meshy.cn: an unreachable or unpublished feed moves
/// on, anything else stops the refresh.
async fn download() -> Result<Vec<u8>, RefreshError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(invalid)?;
    for url in meshy_dcc_updater::meshy_release::install_catalog_urls() {
        match download_from(&client, &url).await {
            Err(RefreshError::Unavailable) => {}
            result => return result,
        }
    }
    Err(RefreshError::Unavailable)
}

async fn download_from(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, RefreshError> {
    let mut response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, "meshy-dcc install-catalog")
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .send()
        .await
        .map_err(|_| RefreshError::Unavailable)?;
    // The CDN answers 403 for an object that is not published yet.
    if matches!(
        response.status(),
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::FORBIDDEN
    ) || response.status().is_server_error()
    {
        return Err(RefreshError::Unavailable);
    }
    if !response.status().is_success() {
        return Err(invalid("unexpected HTTP response from official channel"));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BYTES as u64)
    {
        return Err(invalid("envelope exceeds size limit"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| RefreshError::Unavailable)?
    {
        if bytes.len() + chunk.len() > MAX_BYTES {
            return Err(invalid("envelope exceeds size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(feature = "attestation")]
fn verify(bytes: &[u8], now: u64, require_current: bool) -> Result<ResolvedCatalog, RefreshError> {
    if bytes.len() > MAX_BYTES {
        return Err(invalid("envelope exceeds size limit"));
    }
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(invalid)?;
    let evidence = verify_attested_bytes(
        envelope.catalog.as_bytes(),
        &envelope.attestation.to_string(),
        &GitHubAttestationPolicy::meshy_release(),
    )
    .map_err(|_| invalid("signature, workflow identity, or digest verification failed"))?;
    let payload: Payload = serde_json::from_str(&envelope.catalog).map_err(invalid)?;
    validate_payload(&payload, now, require_current)?;
    let signed_at = evidence
        .integrated_time
        .and_then(|time| u64::try_from(time).ok())
        .ok_or_else(|| invalid("attestation has no valid transparency-log time"))?;
    if signed_at > now.saturating_add(300)
        || signed_at < payload.issued_at.saturating_sub(300)
        || signed_at > payload.expires_at
    {
        return Err(invalid(
            "attestation time does not match the catalog lifetime",
        ));
    }
    Ok(ResolvedCatalog {
        entries: payload.entries,
        provenance: CatalogProvenance {
            source: CatalogSource::Remote,
            latest_checked: true,
            sha256: Some(evidence.sha256),
            source_revision: Some(payload.source_revision),
            issued_at: Some(payload.issued_at),
            expires_at: Some(payload.expires_at),
        },
    })
}

#[cfg(not(feature = "attestation"))]
fn verify(
    _bytes: &[u8],
    _now: u64,
    _require_current: bool,
) -> Result<ResolvedCatalog, RefreshError> {
    Err(RefreshError::VerifierUnavailable)
}

#[cfg(feature = "attestation")]
fn validate_payload(
    payload: &Payload,
    now: u64,
    require_current: bool,
) -> Result<(), RefreshError> {
    if payload.schema_version != 1 || payload.entries.is_empty() {
        return Err(invalid("unsupported schema or empty catalog"));
    }
    if payload.source_revision.len() != 40
        || !payload
            .source_revision
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid("source revision must be a full commit SHA"));
    }
    if payload.issued_at > now.saturating_add(300)
        || payload.expires_at <= payload.issued_at
        || payload.expires_at - payload.issued_at > MAX_LIFETIME
        || (require_current && payload.expires_at <= now)
    {
        return Err(invalid("catalog is expired or has an invalid lifetime"));
    }
    check_entries(&payload.entries, false).map_err(invalid)
}

fn reject_rollback(
    previous: &ResolvedCatalog,
    remote: &ResolvedCatalog,
) -> Result<(), RefreshError> {
    let old = &previous.provenance;
    let new = &remote.provenance;
    if new.issued_at < old.issued_at || (new.issued_at == old.issued_at && new.sha256 != old.sha256)
    {
        return Err(invalid("catalog rollback or conflicting revision"));
    }
    Ok(())
}

fn read_cache(path: &Path) -> Result<Option<Vec<u8>>, RefreshError> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(invalid("cache cannot be read")),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(invalid)?;
    if bytes.len() > MAX_BYTES {
        return Err(invalid("cached envelope exceeds size limit"));
    }
    Ok(Some(bytes))
}

fn persist(path: &Path, bytes: &[u8]) -> Result<(), RefreshError> {
    let parent = path.parent().ok_or(RefreshError::CacheWrite)?;
    std::fs::create_dir_all(parent).map_err(|_| RefreshError::CacheWrite)?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| RefreshError::CacheWrite)?;
    file.write_all(bytes)
        .map_err(|_| RefreshError::CacheWrite)?;
    file.as_file()
        .sync_all()
        .map_err(|_| RefreshError::CacheWrite)?;
    file.persist(path).map_err(|_| RefreshError::CacheWrite)?;
    Ok(())
}

fn persist_verified(
    path: &Path,
    bytes: &[u8],
    remote: &ResolvedCatalog,
    now: u64,
) -> Result<(), RefreshError> {
    let parent = path.parent().ok_or(RefreshError::CacheWrite)?;
    std::fs::create_dir_all(parent).map_err(|_| RefreshError::CacheWrite)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))
        .map_err(|_| RefreshError::CacheWrite)?;
    lock.lock().map_err(|_| RefreshError::CacheWrite)?;
    if remote
        .provenance
        .expires_at
        .is_none_or(|expires| now_seconds().map_or(true, |now| expires <= now))
    {
        return Err(invalid("catalog expired before cache acceptance"));
    }
    // A concurrent invocation may have accepted a newer snapshot during fetch.
    if let Some(current) = read_cache(path)? {
        reject_rollback(&verify(&current, now, false)?, remote)?;
    }
    persist(path, bytes)
}

#[cfg(all(test, feature = "attestation"))]
mod tests;

#[cfg(all(test, not(feature = "attestation")))]
mod slim_tests {
    use super::*;
    use meshy_dcc_test_utils::EnvVarsGuard;

    #[test]
    fn verify_reports_verifier_unavailable_distinct_from_invalid() {
        let err = verify(b"{\"catalog\":\"{}\",\"attestation\":{}}", 1500, false).unwrap_err();
        assert!(matches!(err, RefreshError::VerifierUnavailable));
    }

    #[test]
    fn cached_observation_falls_back_to_bundled_without_consuming_unverified_cache() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("install-catalog-v1.json");
        let signed_like_cache = serde_json::json!({
            "catalog": serde_json::json!({
                "schema_version": 1,
                "source_revision": "a".repeat(40),
                "issued_at": 1_000,
                "expires_at": 9_999_999_999u64,
                "entries": [{
                    "name": "meshy-dcc-unverified-sentinel",
                    "description": "must never be consumed without attestation verification",
                    "dcc": ["unverified-sentinel"]
                }]
            }).to_string(),
            "attestation": {"mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json"}
        });
        std::fs::write(&cache, serde_json::to_vec(&signed_like_cache).unwrap()).unwrap();

        let _env = EnvVarsGuard::set(&[("MESHY_DCC_INSTALL_CACHE", Some(cache.to_str().unwrap()))]);

        let service = super::super::InstallService::cached();
        let resolved = service.load_catalog(None).unwrap();
        assert_eq!(resolved.provenance.source, CatalogSource::Bundled);
        assert!(
            !resolved
                .entries
                .iter()
                .any(|entry| entry.name == "meshy-dcc-unverified-sentinel"),
            "unverified cache entries must never be consumed"
        );

        let observed = super::super::observe_software(None).unwrap();
        assert!(
            observed.get("catalog").is_some() || observed.get("software").is_some(),
            "software observation must succeed with bundled fallback: {observed}"
        );
    }

    #[tokio::test]
    async fn online_refresh_still_rejects_when_verifier_is_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("install-catalog-v1.json");
        std::fs::write(&cache, b"{\"catalog\":\"{}\",\"attestation\":{}}").unwrap();

        let _env = EnvVarsGuard::set(&[("MESHY_DCC_INSTALL_CACHE", Some(cache.to_str().unwrap()))]);

        let err = resolve(false).await.unwrap_err();
        assert!(matches!(err, RefreshError::VerifierUnavailable));
    }
}
