//! The options of a gateway that a restart stopped, kept until a gateway runs
//! with them again.
//!
//! They live in the registry row of the running gateway, which goes with it.
//! A restart that is killed before the new gateway is up would lose them, so it
//! puts them in a file first. Whatever starts the next gateway on that port,
//! the gateway reads the file and removes it once it serves.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::launch_flags::LaunchFlags;

/// Long enough to notice the killed restart and run another command; after
/// that, options that nobody remembers must not come back.
const KEPT_FOR: Duration = Duration::from_secs(10 * 60);

fn path(registry_dir: &Path, port: u16) -> PathBuf {
    registry_dir.join(format!("gateway-restart-{port}.options"))
}

/// Keep `flags` for the next gateway on `port`. Without any there is nothing
/// to keep.
pub fn keep(registry_dir: &Path, port: u16, flags: &LaunchFlags) {
    let text = flags.metadata();
    if text.is_empty() {
        return;
    }
    let path = path(registry_dir, port);
    if let Err(error) = std::fs::write(&path, text) {
        // The restart itself passes them on; only a killed one needs the file.
        tracing::warn!(path = %path.display(), %error, "could not keep the gateway's options");
    }
}

/// The options kept for the next gateway on `port`, unless they are too old.
#[must_use]
pub fn kept(registry_dir: &Path, port: u16) -> LaunchFlags {
    let path = path(registry_dir, port);
    // A time in the future says nothing about the age.
    let fresh = std::fs::metadata(&path)
        .and_then(|file| file.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < KEPT_FOR));
    match std::fs::read_to_string(&path) {
        Ok(text) if fresh => LaunchFlags::parse(&text),
        _ => LaunchFlags::default(),
    }
}

/// Forget them: a gateway on `port` has them now, or was not stopped.
pub fn forget(registry_dir: &Path, port: u16) {
    let _ = std::fs::remove_file(path(registry_dir, port));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch_flags::NO_ADMIN;
    use std::time::SystemTime;

    #[test]
    fn options_are_kept_per_port_for_a_while() {
        let dir = tempfile::tempdir().unwrap();
        let flags = LaunchFlags::new([(NO_ADMIN, Some(true))]);
        keep(dir.path(), 20_001, &flags);
        assert_eq!(kept(dir.path(), 20_001), flags);
        assert_eq!(kept(dir.path(), 20_002), LaunchFlags::default());
        // A restart that knows of none does not drop those of a killed one.
        keep(dir.path(), 20_001, &LaunchFlags::default());
        assert_eq!(kept(dir.path(), 20_001), flags);

        let file = std::fs::File::options()
            .write(true)
            .open(path(dir.path(), 20_001))
            .unwrap();
        let now = SystemTime::now();
        for at in [now - KEPT_FOR, now + Duration::from_secs(60)] {
            file.set_modified(at).unwrap();
            assert_eq!(kept(dir.path(), 20_001), LaunchFlags::default());
        }
        file.set_modified(now).unwrap();
        assert_eq!(kept(dir.path(), 20_001), flags);

        forget(dir.path(), 20_001);
        assert_eq!(kept(dir.path(), 20_001), LaunchFlags::default());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
