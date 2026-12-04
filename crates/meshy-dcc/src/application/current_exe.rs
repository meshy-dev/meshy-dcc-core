//! Real location of the running `meshy-dcc` executable.
//!
//! The directory beside the executable is an install boundary: auto-start
//! looks for `meshy-dcc-server` there, and companion components are installed
//! there. Package managers may put only a symlink on `PATH` (Homebrew, npm
//! shims, WinGet portable `Links`), and `std::env::current_exe()` can report
//! that link. A sibling lookup derived from it then lands in the link's
//! directory: an installed `meshy-dcc-server` is missed, and a component is
//! reported missing or installed beside the link.
//!
//! [`current_exe`] resolves the link first so every sibling lookup agrees on
//! the directory that holds the real binary, the one the installer and the
//! updater write to.

use std::path::{Path, PathBuf};

use anyhow::Context;

/// Return the running executable with symlinks resolved.
///
/// Falls back to the path `std::env::current_exe()` reports when it cannot be
/// resolved, so callers keep working on an unreadable path.
pub fn current_exe() -> anyhow::Result<PathBuf> {
    let reported = std::env::current_exe().context("cannot resolve the meshy-dcc executable")?;
    Ok(resolve(&reported))
}

/// Resolve `path` to the file it points at, or return it unchanged when it
/// cannot be resolved.
///
/// On Windows `std::fs::canonicalize` returns a verbatim `\\?\` path; the
/// prefix is dropped again so paths stay readable in command output.
pub fn resolve(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(resolved) => without_verbatim_prefix(resolved),
        Err(_) => path.to_path_buf(),
    }
}

/// `\\?\C:\x` becomes `C:\x` and `\\?\UNC\server\share` becomes
/// `\\server\share`. A path that is not valid UTF-8 keeps its prefix: a lossy
/// conversion could name a file that does not exist.
#[cfg(windows)]
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path;
    };
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

#[cfg(not(windows))]
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// Test fixture: a real install directory and a separate directory whose
/// `meshy-dcc` is a symlink to the real binary. `None` when this host cannot
/// create symlinks (Windows without Developer Mode or admin rights).
#[cfg(test)]
pub(crate) fn symlinked_install(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let install_dir = root.join("install");
    let links_dir = root.join("links");
    std::fs::create_dir_all(&install_dir).unwrap();
    std::fs::create_dir_all(&links_dir).unwrap();
    let name = if cfg!(windows) {
        "meshy-dcc.exe"
    } else {
        "meshy-dcc"
    };
    let real_exe = install_dir.join(name);
    std::fs::write(&real_exe, b"real binary").unwrap();
    let link_exe = links_dir.join(name);
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&real_exe, &link_exe);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&real_exe, &link_exe);
    linked.ok()?;
    Some((real_exe, link_exe))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlinked_executable_resolves_to_the_real_directory() {
        let root = tempfile::tempdir().unwrap();
        let Some((real_exe, link_exe)) = symlinked_install(root.path()) else {
            return;
        };

        let resolved = resolve(&link_exe);
        assert_eq!(resolved, resolve(&real_exe));
        assert_eq!(
            resolved.parent().unwrap(),
            resolve(real_exe.parent().unwrap())
        );
    }

    #[test]
    fn unresolvable_paths_are_returned_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("meshy-dcc");

        assert_eq!(resolve(&missing), missing);
    }

    #[test]
    fn current_exe_is_absolute() {
        assert!(current_exe().unwrap().is_absolute());
    }

    #[cfg(windows)]
    #[test]
    fn windows_verbatim_prefix_is_dropped() {
        for (raw, expected) in [
            (r"\\?\C:\Tools\meshy-dcc.exe", r"C:\Tools\meshy-dcc.exe"),
            (
                r"\\?\UNC\server\share\meshy-dcc.exe",
                r"\\server\share\meshy-dcc.exe",
            ),
            (r"C:\Tools\meshy-dcc.exe", r"C:\Tools\meshy-dcc.exe"),
        ] {
            assert_eq!(
                without_verbatim_prefix(PathBuf::from(raw)),
                PathBuf::from(expected)
            );
        }
    }
}
