//! The catalog connector installs use now, for readers on a request path.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use super::ResolvedCatalog;
use crate::application::install::InstallService;
use crate::application::lifecycle::configured_catalog;
use crate::application::scene_import::ConnectorCatalog;
use crate::domain::install_catalog::CatalogSource;

/// How long the bundled catalog stands in for a file that was refused before
/// that file is read again: it may have been locked, or the clock wrong.
const REFUSED_SECS: u64 = 30;

/// The last file read, and what it gave.
struct Loaded {
    path: Option<PathBuf>,
    stamp: Option<(SystemTime, u64)>,
    /// Unix time from which the file is read again although it is unchanged.
    until: u64,
    catalog: Arc<ConnectorCatalog>,
}

impl ConnectorCatalog {
    /// The catalog `install` and the management page use, as last saved on
    /// this machine: `MESHY_DCC_CATALOG_PATH`, else the signed cache; the
    /// bundled one when there is none or it is refused (a bad signature,
    /// expired). No network. The file is read and verified once per change,
    /// so a refresh takes effect on the next call.
    pub fn current() -> Arc<Self> {
        static LOADED: Mutex<Option<Loaded>> = Mutex::new(None);
        let configured = configured_catalog();
        let path = configured.clone().or_else(|| super::cache_path().ok());
        current_from(&LOADED, path, super::now_seconds().unwrap_or(0), || {
            let service = if configured.is_some() {
                InstallService::bundled()
            } else {
                InstallService::cached()
            };
            service.load_catalog(configured.as_deref()).ok()
        })
    }
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

fn current_from(
    loaded: &Mutex<Option<Loaded>>,
    path: Option<PathBuf>,
    now: u64,
    load: impl FnOnce() -> Option<ResolvedCatalog>,
) -> Arc<ConnectorCatalog> {
    // Taken before the read: a file replaced meanwhile is read again.
    let stamp = path.as_deref().and_then(stamp);
    let mut loaded = loaded.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(last) = loaded.as_ref()
        && last.path == path
        && last.stamp == stamp
        && now < last.until
    {
        return last.catalog.clone();
    }
    let (catalog, until) = match load() {
        Some(resolved) => (
            if resolved.provenance.source == CatalogSource::Bundled {
                ConnectorCatalog::bundled()
            } else {
                Arc::new(ConnectorCatalog::new(resolved.entries))
            },
            resolved.provenance.expires_at.unwrap_or(u64::MAX),
        ),
        None => {
            tracing::warn!("installation catalog refused; using the bundled one");
            (
                ConnectorCatalog::bundled(),
                now.saturating_add(REFUSED_SECS),
            )
        }
    };
    *loaded = Some(Loaded {
        path,
        stamp,
        until,
        catalog: catalog.clone(),
    });
    catalog
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::domain::install_catalog::CatalogProvenance;

    #[test]
    fn a_file_is_read_once_until_it_changes_or_expires() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("catalog.json");
        let slot = Mutex::new(None);
        let loads = Cell::new(0);
        let at = |now, found: Option<Option<u64>>| {
            current_from(&slot, Some(file.clone()), now, || {
                loads.set(loads.get() + 1);
                found.map(|expires_at| ResolvedCatalog {
                    entries: Vec::new(),
                    provenance: CatalogProvenance {
                        expires_at,
                        ..CatalogProvenance::local(CatalogSource::Cache)
                    },
                })
            })
        };
        let bundled = |catalog: &Arc<_>| Arc::ptr_eq(catalog, &ConnectorCatalog::bundled());

        std::fs::write(&file, "1").unwrap();
        let first = at(100, Some(Some(200)));
        assert!(!bundled(&first));
        assert!(Arc::ptr_eq(&first, &at(199, None)));
        assert_eq!(loads.get(), 1);

        // Expired, and refused from then on; read again only now and then.
        assert!(bundled(&at(200, None)));
        assert!(bundled(&at(229, Some(None))));
        assert_eq!(loads.get(), 2);
        assert!(!bundled(&at(230, Some(None))));
        assert_eq!(loads.get(), 3);

        // Replaced, then removed.
        std::fs::write(&file, "22").unwrap();
        assert!(bundled(&at(231, None)));
        std::fs::remove_file(&file).unwrap();
        assert!(!bundled(&at(232, Some(None))));
        assert_eq!(loads.get(), 5);
    }
}
