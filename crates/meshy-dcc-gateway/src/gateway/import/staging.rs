//! Remove staging directories that no job will use again.
//!
//! A gateway that stops or restarts loses its jobs, and the files they
//! downloaded stay behind. At start-up and every hour, a directory under the
//! staging root that this version created ([`STAGING_MARKER`]), that none of
//! this service's jobs refers to and that has not changed for an hour is
//! removed. A job that ends with an unknown outcome rewrites the marker, so
//! its files stay an hour after it ended. The hour keeps the directories of
//! another import service or gateway process sharing the root safe; the
//! marker keeps those an earlier release left, which its scenes may still
//! refer to.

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
            let swept = root.clone();
            let _ = tokio::task::spawn_blocking(move || {
                sweep(&swept, &referenced, SystemTime::now());
            })
            .await;
            tokio::time::sleep(SWEEP_INTERVAL).await;
        }
    });
}

/// Remove the directories under `root` that this version created, that are
/// not `referenced`, and whose entries and marker were last changed
/// [`ORPHAN_AGE`] or more before `now`.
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
        let marker = std::fs::symlink_metadata(path.join(STAGING_MARKER))
            .and_then(|marker| marker.modified())
            .ok();
        let old = meta
            .modified()
            .ok()
            .into_iter()
            .chain(marker)
            .max()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= ORPHAN_AGE);
        if old && let Err(error) = std::fs::remove_dir_all(&path) {
            tracing::warn!(error = %error, "could not remove an old staging directory");
        }
    }
}

#[cfg(test)]
pub(super) fn set_mtime(path: &Path, age: Duration) {
    let target = SystemTime::now() - age;
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES (0x0100) + FILE_FLAG_BACKUP_SEMANTICS (0x0200_0000)
        // permits SetFileTime/set_modified on both files and directories on Windows.
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap()
    };
    #[cfg(not(windows))]
    let file = std::fs::File::open(path).unwrap();
    file.set_modified(target).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refreshed_marker_keeps_a_directory_for_another_hour() {
        let root = tempfile::tempdir().unwrap();
        let make = |name: &str, marker_age: Duration| {
            let dir = root.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let marker = dir.join(STAGING_MARKER);
            std::fs::write(&marker, b"").unwrap();
            set_mtime(&marker, marker_age);
            set_mtime(&dir, Duration::from_secs(3 * 3600));
            dir
        };
        // Downloaded three hours ago; its job ended with an unknown outcome
        // ten minutes ago (in another import service of the gateway).
        let recent_end = make("req-recent", Duration::from_secs(600));
        let old = make("req-old", Duration::from_secs(2 * 3600));

        sweep(root.path(), &[], SystemTime::now());
        assert!(
            recent_end.exists(),
            "kept until an hour after its job ended"
        );
        assert!(!old.exists());
    }

    #[test]
    fn a_directory_a_job_refers_to_is_kept_however_old() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("req-waiting");
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join(STAGING_MARKER);
        std::fs::write(&marker, b"").unwrap();
        set_mtime(&marker, Duration::from_secs(5 * 3600));
        set_mtime(&dir, Duration::from_secs(5 * 3600));

        sweep(root.path(), std::slice::from_ref(&dir), SystemTime::now());
        assert!(dir.exists());
        sweep(root.path(), &[], SystemTime::now());
        assert!(!dir.exists());
    }
}
