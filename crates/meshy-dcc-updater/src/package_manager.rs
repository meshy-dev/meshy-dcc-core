//! Detection for package-manager-owned installations.
//!
//! `meshy-dcc update apply` replaces `current_exe` on the next launch. When a
//! package manager owns that file, replacing it fights the manager's version
//! authority: `pip install --upgrade meshy-dcc` and a self-applied binary
//! update would keep overwriting each other. Package-managed installations must
//! therefore upgrade through the package manager, which is what Homebrew's
//! packaging policy requires as well.
//!
//! The native install keeps self-update. The npm platform packages ship a
//! marker file next to the binary, and that marker is the contract between
//! the two:
//!
//! ```json
//! {
//!   "schema_version": 1,
//!   "distribution": "meshy-dcc",
//!   "manager": "npm",
//!   "version": "0.20.34",
//!   "platform": "windows-x86_64",
//!   "binary": "meshy-dcc.exe"
//! }
//! ```
//!
//! The marker lives beside `current_exe` on purpose: the same directory is the
//! one the component service uses to place `dcc-cua`, so "who owns this
//! directory" has exactly one answer.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Marker file written by package managers that install this CLI.
pub const MARKER_FILE_NAME: &str = "meshy-dcc.package-manager.json";

/// Marker schema this build understands.
pub const MARKER_SCHEMA_VERSION: u64 = 1;

/// Contents of [`MARKER_FILE_NAME`].
///
/// Unknown keys are ignored and numeric fields default to `0` so a marker
/// written by a newer wrapper stays readable by an older CLI.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PackageManagerMarker {
    pub schema_version: u64,
    pub distribution: String,
    pub manager: String,
    pub version: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub binary: String,
}

impl PackageManagerMarker {
    /// Human-readable instruction shown when self-update is refused.
    pub fn upgrade_hint(&self) -> String {
        match self.manager.as_str() {
            "pypi" => "upgrade it with your Python package manager, for example \
                       `uv tool upgrade meshy-dcc`, `pipx upgrade meshy-dcc`, or \
                       `pip install --upgrade meshy-dcc`"
                .to_string(),
            "npm" => "upgrade it with `npm install -g meshy-dcc@latest`".to_string(),
            other => format!("upgrade it through {other} instead of `meshy-dcc update apply`"),
        }
    }

    /// The command of [`Self::upgrade_hint`], where there is just one.
    #[must_use]
    pub fn upgrade_command(&self) -> Option<&'static [&'static str]> {
        (self.manager == "npm").then_some(&["npm", "install", "-g", "meshy-dcc@latest"])
    }

    /// Message returned by `meshy-dcc update apply`.
    pub fn blocked_message(&self) -> String {
        format!(
            "meshy-dcc {} is managed by the {} package manager; {}",
            self.version,
            self.manager,
            self.upgrade_hint()
        )
    }
}

/// Return the marker path that governs the executable at `current_exe`.
pub fn marker_path_for(current_exe: &Path) -> Option<PathBuf> {
    Some(current_exe.parent()?.join(MARKER_FILE_NAME))
}

/// Read and validate the marker beside `current_exe`, if it exists.
///
/// The path is resolved first, so a package manager that exposes the binary
/// through a symlink is still detected from the marker beside the real binary.
pub fn read_marker_for(current_exe: &Path) -> Option<PackageManagerMarker> {
    let resolved = fs::canonicalize(current_exe).unwrap_or_else(|_| current_exe.to_path_buf());
    let path = marker_path_for(&resolved)?;
    let raw = fs::read_to_string(&path).ok()?;
    let marker: PackageManagerMarker = serde_json::from_str(&raw).ok()?;
    (marker.schema_version == MARKER_SCHEMA_VERSION).then_some(marker)
}

/// Return the marker governing this process, or `None` for a direct install.
pub fn detect() -> Option<PackageManagerMarker> {
    read_marker_for(&crate::current_exe().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker_json(manager: &str) -> String {
        serde_json::json!({
            "schema_version": MARKER_SCHEMA_VERSION,
            "distribution": "meshy-dcc",
            "manager": manager,
            "version": "0.20.34",
            "platform": "windows-x86_64",
            "binary": "meshy-dcc-bin.exe",
        })
        .to_string()
    }

    #[test]
    fn marker_is_detected_through_a_symlinked_executable() {
        let root = tempfile::tempdir().unwrap();
        let package_dir = root.path().join("package");
        let links_dir = root.path().join("links");
        fs::create_dir_all(&package_dir).unwrap();
        fs::create_dir_all(&links_dir).unwrap();
        let real_exe = package_dir.join("meshy-dcc");
        fs::write(&real_exe, b"binary").unwrap();
        fs::write(package_dir.join(MARKER_FILE_NAME), marker_json("winget")).unwrap();
        let link_exe = links_dir.join("meshy-dcc");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real_exe, &link_exe);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&real_exe, &link_exe);
        if linked.is_err() {
            // Windows needs Developer Mode or admin rights for symlinks.
            return;
        }
        let marker = read_marker_for(&link_exe).expect("marker must survive the symlink");
        assert_eq!(marker.manager, "winget");
    }

    #[test]
    fn missing_marker_is_not_package_managed() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_marker_for(&dir.path().join("meshy-dcc")).is_none());
    }

    #[test]
    fn marker_beside_the_executable_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("meshy-dcc");
        fs::write(dir.path().join(MARKER_FILE_NAME), marker_json("pypi")).unwrap();

        let marker = read_marker_for(&exe).expect("marker should be detected");
        assert_eq!(marker.manager, "pypi");
        assert_eq!(marker.version, "0.20.34");
        assert_eq!(marker.binary, "meshy-dcc-bin.exe");
    }

    #[test]
    fn malformed_marker_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("meshy-dcc");
        fs::write(dir.path().join(MARKER_FILE_NAME), "{not json").unwrap();
        assert!(read_marker_for(&exe).is_none());
    }

    #[test]
    fn marker_from_a_future_schema_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("meshy-dcc");
        fs::write(
            dir.path().join(MARKER_FILE_NAME),
            serde_json::json!({
                "schema_version": MARKER_SCHEMA_VERSION + 1,
                "distribution": "meshy-dcc",
                "manager": "pypi",
                "version": "9.9.9",
            })
            .to_string(),
        )
        .unwrap();
        assert!(read_marker_for(&exe).is_none());
    }

    #[test]
    fn pypi_marker_explains_how_to_upgrade() {
        let marker: PackageManagerMarker = serde_json::from_str(&marker_json("pypi")).unwrap();
        let hint = marker.upgrade_hint();
        assert!(hint.contains("uv tool upgrade meshy-dcc"), "{hint}");
        assert!(
            marker
                .blocked_message()
                .contains("managed by the pypi package manager")
        );
    }

    #[test]
    fn unknown_manager_still_names_itself() {
        let marker: PackageManagerMarker = serde_json::from_str(&marker_json("winget")).unwrap();
        assert!(marker.upgrade_hint().contains("winget"));
    }
}
