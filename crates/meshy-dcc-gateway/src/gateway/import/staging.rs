//! Remove staging directories that no job will use again.
//!
//! A gateway that stops or restarts loses its jobs, and the files they
//! downloaded stay behind. At start-up and every hour, a directory under the
//! staging root that this version created ([`STAGING_MARKER`]), that none of
//! this service's jobs refers to and that has not changed for an hour is
//! removed. The hour keeps the directories of another gateway process
//! sharing the root (one on another port) safe; the marker keeps those an
//! earlier release left, which its scenes may still refer to.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use meshy_dcc_cloud::asset::STAGING_MARKER;

use super::jobs::ImportJobStore;

/// How old an unreferenced staging directory must be to be removed.
pub(crate) const ORPHAN_AGE: Duration = Duration::from_secs(3600);

/// How often the sweep runs after the first one.
pub(crate) const SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

/// Sweep `root` now and every [`SWEEP_INTERVAL`] while `jobs` is in use.
/// Does nothing outside a Tokio runtime.
pub(crate) fn spawn_staging_sweeper(jobs: &ImportJobStore, root: &Path) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = jobs.downgrade();
    let root = root.to_path_buf();
    runtime.spawn(async move {
        loop {
            let Some(jobs) = ImportJobStore::upgrade(&weak) else {
                return;
            };
            let referenced = jobs.staged_dirs();
            drop(jobs);
            sweep(&root, &referenced, SystemTime::now());
            tokio::time::sleep(SWEEP_INTERVAL).await;
        }
    });
}

/// Remove the directories under `root` that this version created, that are
/// not `referenced` and were last changed [`ORPHAN_AGE`] or more before `now`.
pub(crate) fn sweep(root: &Path, referenced: &[PathBuf], now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir()
            || referenced.iter().any(|dir| dir == &path)
            || !path.join(STAGING_MARKER).is_file()
        {
            continue;
        }
        let old = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= ORPHAN_AGE);
        if old && let Err(error) = std::fs::remove_dir_all(&path) {
            tracing::warn!(error = %error, "could not remove an old staging directory");
        }
    }
}
