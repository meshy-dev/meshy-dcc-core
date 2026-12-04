//! Atomic runtime port discovery file (`gateway.json`).
//!
//! Writes the gateway's actual bound loopback address, port, and PID atomically
//! to `~/.meshy-dcc/gateway.json` (or `<MESHY_DCC_DATA_DIR>/gateway.json` when
//! `MESHY_DCC_DATA_DIR` is set) and removes it on graceful exit — only if the
//! on-disk record still belongs to this process/port so a yielding gateway
//! never clobbers its successor's discovery record.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::types::DEFAULT_GATEWAY_PORT;

/// Environment variable overriding the root directory for `gateway.json`.
pub const DATA_DIR_ENV: &str = "MESHY_DCC_DATA_DIR";

/// Discovery file written by the active gateway listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayDiscoveryRecord {
    pub schema_version: u32,
    pub host: String,
    pub port: u16,
    pub url: String,
    pub pid: u32,
    pub version: String,
    pub port_conflict_fallback: bool,
    pub started_at_unix: u64,
}

impl GatewayDiscoveryRecord {
    #[must_use]
    pub fn from_addr(addr: SocketAddr, version: impl Into<String>) -> Self {
        let host = addr.ip().to_string();
        let port = addr.port();
        let url = if addr.is_ipv6() {
            format!("http://[{host}]:{port}")
        } else {
            format!("http://{host}:{port}")
        };
        let started_at_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self {
            schema_version: 1,
            host,
            port,
            url,
            pid: std::process::id(),
            version: version.into(),
            port_conflict_fallback: port != DEFAULT_GATEWAY_PORT,
            started_at_unix,
        }
    }
}

/// Resolve the runtime `gateway.json` path:
/// `<MESHY_DCC_DATA_DIR>/gateway.json` if `MESHY_DCC_DATA_DIR` is set and non-empty,
/// else `~/.meshy-dcc/gateway.json`.
#[must_use]
pub fn gateway_discovery_path() -> PathBuf {
    gateway_discovery_path_with(
        std::env::var_os(DATA_DIR_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        dirs::home_dir(),
    )
}

#[must_use]
pub(crate) fn gateway_discovery_path_with(
    data_dir_override: Option<PathBuf>,
    home_dir: Option<PathBuf>,
) -> PathBuf {
    if let Some(root) = data_dir_override {
        return root.join("gateway.json");
    }
    home_dir
        .unwrap_or_else(std::env::temp_dir)
        .join(".meshy-dcc")
        .join("gateway.json")
}

/// Write `record` atomically to `path` via a sibling temporary file + persist.
pub fn write_discovery_record(path: &Path, record: &GatewayDiscoveryRecord) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut tmp, record)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Read an existing `gateway.json` if present and valid.
pub fn read_discovery_record(path: &Path) -> Option<GatewayDiscoveryRecord> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// RAII guard that removes `gateway.json` on drop iff the file still belongs
/// to this `(pid, port)`.
#[derive(Debug)]
pub struct GatewayDiscoveryFileGuard {
    path: PathBuf,
    pid: u32,
    port: u16,
}

impl GatewayDiscoveryFileGuard {
    /// Publish `record` to `path` and return a guard that cleans it up on drop.
    pub fn create_at(path: PathBuf, record: &GatewayDiscoveryRecord) -> std::io::Result<Self> {
        write_discovery_record(&path, record)?;
        Ok(Self {
            path,
            pid: record.pid,
            port: record.port,
        })
    }

    /// Publish `gateway.json` for a running gateway listener.
    ///
    /// In unit tests (`cfg!(test)`), skips writing to the developer's real
    /// `~/.meshy-dcc/gateway.json` unless `MESHY_DCC_DATA_DIR` is explicitly set.
    #[must_use]
    pub fn publish_for_listener(addr: SocketAddr, version: &str) -> Option<Self> {
        let has_override = std::env::var_os(DATA_DIR_ENV).is_some_and(|v| !v.is_empty());
        if cfg!(test) && !has_override {
            return None;
        }
        let path = gateway_discovery_path();
        let record = GatewayDiscoveryRecord::from_addr(addr, version);
        match Self::create_at(path.clone(), &record) {
            Ok(guard) => {
                tracing::debug!(
                    path = %path.display(),
                    port = addr.port(),
                    pid = record.pid,
                    "Published gateway runtime discovery file"
                );
                Some(guard)
            }
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "Failed to write gateway runtime discovery file"
                );
                None
            }
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for GatewayDiscoveryFileGuard {
    fn drop(&mut self) {
        if let Some(current) = read_discovery_record(&self.path)
            && (current.pid != self.pid || current.port != self.port)
        {
            // A newer gateway process/port already replaced the file; leave it intact.
            return;
        }
        let _ = std::fs::remove_file(&self.path);
    }
}
