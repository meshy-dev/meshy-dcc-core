//! # meshy-dcc-paths
//!
//! Cross-platform application directory helpers for the Meshy DCC ecosystem.
//!
//! Backed by the [`dirs`] crate. Resolves and creates standard
//! per-user directories under a single [`APP_NAME`]-rooted subtree:
//!
//! * [`get_config_dir`] — `$XDG_CONFIG_HOME/meshy-dcc` (Linux) /
//!   `%APPDATA%\meshy-dcc` (Windows) / `~/Library/Application Support/meshy-dcc` (macOS)
//! * [`get_data_dir`] — `$XDG_DATA_HOME/meshy-dcc` etc.
//! * [`get_log_dir`] — local data dir + `log/`
//! * [`get_tools_dir`] — DCC-scoped action storage under data dir
//!
//! All helpers are infallible from the API perspective (return
//! [`FilesystemError`]) and create the directory as a side-effect.
//!
//! When [`ENV_DATA_DIR`] is set, config, data, log and state resolve to that
//! directory instead (cache to its `cache/`), so tests and relocated installs
//! leave the user's home untouched. `MESHY_DCC_LOG_DIR` still wins for logs.
//!
//! Skill-domain path resolution (search-path env vars, scope-aware
//! discovery, `copy_skill_to_*_dir`) lives in
//! [`meshy-dcc-skills`](https://docs.rs/meshy-dcc-skills) — this crate is
//! intentionally restricted to the platform-dir building blocks.

use std::path::{Path, PathBuf};

/// Application name used for platform-specific directory resolution.
pub const APP_NAME: &str = "meshy-dcc";
/// Application author identifier (exposed to Python consumers).
pub const APP_AUTHOR: &str = "meshy-dcc";
/// Overrides the `meshy-dcc` data root (the CLI's adapters and installs live
/// there too).
pub const ENV_DATA_DIR: &str = "MESHY_DCC_DATA_DIR";
/// Overrides the log directory.
pub const ENV_LOG_DIR: &str = "MESHY_DCC_LOG_DIR";
/// Overrides the instance registry directory; it wins over every default.
pub const ENV_REGISTRY_DIR: &str = "MESHY_DCC_REGISTRY_DIR";
/// Name of the temp-dir registry used before the user registry existed.
pub const LEGACY_REGISTRY_DIR_NAME: &str = "meshy-dcc-registry";

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The `MESHY_DCC_DATA_DIR` root, when set.
#[must_use]
pub fn data_dir_override() -> Option<PathBuf> {
    env_dir(ENV_DATA_DIR)
}

/// Structured error type for filesystem operations.
#[derive(Debug)]
#[non_exhaustive]
pub enum FilesystemError {
    /// The requested directory type is not recognized.
    UnknownDirType(String),
    /// The platform-specific base directory could not be determined.
    PlatformDirNotFound(String),
    /// An I/O error occurred (e.g. directory creation failed).
    Io(std::io::Error),
    /// The instance registry cannot be placed: no absolute user home or data
    /// root was found.
    RegistryDirUnresolved(String),
}

impl std::fmt::Display for FilesystemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownDirType(t) => write!(f, "Unknown directory type: {t}"),
            Self::PlatformDirNotFound(t) => write!(f, "Cannot determine {t} directory"),
            Self::Io(e) => write!(f, "Filesystem I/O error: {e}"),
            Self::RegistryDirUnresolved(reason) => write!(
                f,
                "Cannot place the instance registry: {reason}; set {ENV_REGISTRY_DIR} to an absolute directory"
            ),
        }
    }
}

impl std::error::Error for FilesystemError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for FilesystemError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for FilesystemError {
    fn from(err: serde_json::Error) -> Self {
        Self::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    }
}

#[cfg(feature = "python-bindings")]
impl From<FilesystemError> for pyo3::PyErr {
    fn from(err: FilesystemError) -> pyo3::PyErr {
        match err {
            FilesystemError::UnknownDirType(_) => {
                pyo3::exceptions::PyValueError::new_err(err.to_string())
            }
            FilesystemError::PlatformDirNotFound(_)
            | FilesystemError::Io(_)
            | FilesystemError::RegistryDirUnresolved(_) => {
                pyo3::exceptions::PyOSError::new_err(err.to_string())
            }
        }
    }
}

// ── Internal PathBuf helpers (no String↔PathBuf round-trips) ──

fn platform_dir_path(dir_type: &str) -> Result<PathBuf, FilesystemError> {
    platform_dir_under(dir_type, data_dir_override())
}

fn platform_dir_under(
    dir_type: &str,
    data_root: Option<PathBuf>,
) -> Result<PathBuf, FilesystemError> {
    let dir = match (data_root, dir_type) {
        (Some(root), "config" | "data" | "log" | "state") => root,
        (Some(root), "cache") => root.join("cache"),
        _ => platform_base(dir_type)?.join(APP_NAME),
    };
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn platform_base(dir_type: &str) -> Result<PathBuf, FilesystemError> {
    let base = match dir_type {
        "config" => dirs::config_dir(),
        "data" => dirs::data_dir(),
        "cache" => dirs::cache_dir(),
        "log" | "state" => dirs::data_local_dir(),
        "documents" => dirs::document_dir(),
        _ => return Err(FilesystemError::UnknownDirType(dir_type.to_string())),
    };
    base.ok_or_else(|| FilesystemError::PlatformDirNotFound(dir_type.to_string()))
}

fn data_dir_path() -> Result<PathBuf, FilesystemError> {
    platform_dir_path("data")
}

/// Convert a [`Path`] to a lossy `String`.
#[must_use]
pub fn path_to_string(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Get a platform-specific directory path.
///
/// # Errors
/// Returns [`FilesystemError`] if the directory type is unknown or the platform dir cannot be determined.
#[must_use = "this returns the directory path and also creates it as a side effect"]
pub fn get_platform_dir(dir_type: &str) -> Result<String, FilesystemError> {
    platform_dir_path(dir_type).map(|p| path_to_string(&p))
}

/// Get config directory.
///
/// # Errors
/// Returns [`FilesystemError`] if the platform config dir cannot be determined.
#[must_use = "this returns the directory path and also creates it as a side effect"]
pub fn get_config_dir() -> Result<String, FilesystemError> {
    get_platform_dir("config")
}

/// Get data directory.
///
/// # Errors
/// Returns [`FilesystemError`] if the platform data dir cannot be determined.
#[must_use = "this returns the directory path and also creates it as a side effect"]
pub fn get_data_dir() -> Result<String, FilesystemError> {
    get_platform_dir("data")
}

/// Get log directory: `MESHY_DCC_LOG_DIR`, else the log root's `log/`.
///
/// # Errors
/// Returns [`FilesystemError`] if the platform dir cannot be determined or directory creation fails.
#[must_use = "this returns the directory path and also creates it as a side effect"]
pub fn get_log_dir() -> Result<String, FilesystemError> {
    log_dir_under(env_dir(ENV_LOG_DIR), data_dir_override()).map(|dir| path_to_string(&dir))
}

fn log_dir_under(
    log_dir: Option<PathBuf>,
    data_root: Option<PathBuf>,
) -> Result<PathBuf, FilesystemError> {
    let dir = match log_dir {
        Some(dir) => dir,
        None => platform_dir_under("log", data_root)?.join("log"),
    };
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Get DCC-specific tools directory.
///
/// # Errors
/// Returns [`FilesystemError`] if the platform data dir cannot be determined or directory creation fails.
#[must_use = "this returns the directory path and also creates it as a side effect"]
pub fn get_tools_dir(dcc_name: &str) -> Result<String, FilesystemError> {
    let dir = data_dir_path()?.join("actions").join(dcc_name);
    std::fs::create_dir_all(&dir)?;
    Ok(path_to_string(&dir))
}

// ── Instance registry ──

/// Default instance registry directory, shared by the CLI, the gateway, the
/// server, the sidecar and the adapters.
///
/// `MESHY_DCC_REGISTRY_DIR` wins as given; otherwise [`user_registry_dir`].
/// The directory is not created.
///
/// # Errors
/// [`FilesystemError::RegistryDirUnresolved`] when no absolute user home or
/// data root exists.
pub fn default_registry_dir() -> Result<PathBuf, FilesystemError> {
    match env_dir(ENV_REGISTRY_DIR) {
        Some(dir) => Ok(dir),
        None => user_registry_dir(),
    }
}

/// The registry every process of this user shares, ignoring
/// `MESHY_DCC_REGISTRY_DIR`: `$MESHY_DCC_DATA_DIR/registry` when the data root
/// is set, else `~/.meshy-dcc/registry`. Unlike the temp directory, the home
/// is the same for an agent's sandboxed shell and a desktop-launched app.
///
/// # Errors
/// [`FilesystemError::RegistryDirUnresolved`] when the data root or home is
/// relative or the home cannot be found.
pub fn user_registry_dir() -> Result<PathBuf, FilesystemError> {
    registry_dir_under(data_dir_override(), user_home())
}

/// The temp-dir registry used before [`user_registry_dir`]. Connectors built
/// on older releases still register there when started outside
/// `meshy-dcc start-instance`.
#[must_use]
pub fn legacy_registry_dir() -> PathBuf {
    std::env::temp_dir().join(LEGACY_REGISTRY_DIR_NAME)
}

/// The registry read alongside `primary` while connectors move from the
/// temp-dir registry to the user registry: the legacy registry for the user
/// registry, and the user registry for the legacy one. `None` for any other
/// directory, so a registry chosen elsewhere is never merged with another.
///
/// The comparison is by path, not by how the path was chosen: the CLI hands
/// its default to the gateway it starts, and `start-instance` to the host, as
/// `MESHY_DCC_REGISTRY_DIR`, and both must still read the other registry.
/// Callers only read the returned directory; nothing is written to it.
#[must_use]
pub fn transition_registry_dir(primary: &Path) -> Option<PathBuf> {
    transition_peer(primary, user_registry_dir().ok(), legacy_registry_dir())
}

fn user_home() -> Option<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env_dir(name).or_else(dirs::home_dir)
}

fn registry_dir_under(
    data_root: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Result<PathBuf, FilesystemError> {
    if let Some(root) = data_root {
        if !root.is_absolute() {
            return Err(FilesystemError::RegistryDirUnresolved(format!(
                "{ENV_DATA_DIR} is not absolute ({})",
                root.display()
            )));
        }
        return Ok(root.join("registry"));
    }
    let home = home.ok_or_else(|| {
        FilesystemError::RegistryDirUnresolved("the user home is unknown".to_string())
    })?;
    if !home.is_absolute() {
        return Err(FilesystemError::RegistryDirUnresolved(format!(
            "the user home is not absolute ({})",
            home.display()
        )));
    }
    Ok(home.join(".meshy-dcc").join("registry"))
}

fn transition_peer(primary: &Path, user: Option<PathBuf>, legacy: PathBuf) -> Option<PathBuf> {
    let user = user?;
    let (primary_key, user_key, legacy_key) = (
        comparable_path(primary),
        comparable_path(&user),
        comparable_path(&legacy),
    );
    if user_key == legacy_key {
        None
    } else if primary_key == user_key {
        Some(legacy)
    } else if primary_key == legacy_key {
        Some(user)
    } else {
        None
    }
}

/// `path` as compared by [`transition_peer`]: symlinks resolved (macOS
/// `/tmp` is `/private/tmp`, `/var` is `/private/var`) and, on Windows,
/// without case or the `\\?\` prefix.
fn comparable_path(path: &Path) -> PathBuf {
    let resolved = resolve_symlinks(path);
    if cfg!(windows) {
        PathBuf::from(fold_windows_path(&resolved.to_string_lossy()))
    } else {
        resolved
    }
}

/// `path` canonicalized when it exists; otherwise its longest existing
/// ancestor canonicalized, with the remaining components appended.
fn resolve_symlinks(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(existing) {
            return rest.iter().rev().fold(real, |dir, name| dir.join(name));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// A Windows path spelled for comparison: no `\\?\` (or `\\?\UNC\`)
/// prefix, backslashes, no trailing separator, lower case.
fn fold_windows_path(path: &str) -> String {
    let path = if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_string()
    };
    path.replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

// ── Python bindings ──

#[cfg(feature = "python-bindings")]
pub mod python;

#[cfg(feature = "python-bindings")]
pub use python::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_app_name_not_empty() {
        assert_eq!(APP_NAME, "meshy-dcc");
    }

    #[test]
    fn test_get_platform_dir_config() {
        let result = get_platform_dir("config");
        assert!(result.is_ok());
        assert!(result.unwrap().contains("meshy-dcc"));
    }

    #[test]
    fn test_get_platform_dir_data() {
        assert!(get_platform_dir("data").is_ok());
    }

    #[test]
    fn test_get_platform_dir_cache() {
        assert!(get_platform_dir("cache").is_ok());
    }

    #[test]
    fn test_get_platform_dir_log() {
        assert!(get_platform_dir("log").is_ok());
    }

    #[test]
    fn test_get_platform_dir_state() {
        assert!(get_platform_dir("state").is_ok());
    }

    #[test]
    fn data_dir_override_roots_every_platform_dir() {
        let root = std::env::temp_dir().join(format!("meshy-dcc-paths-{}", std::process::id()));
        for dir_type in ["config", "data", "log", "state"] {
            assert_eq!(
                platform_dir_under(dir_type, Some(root.clone())).unwrap(),
                root
            );
        }
        assert_eq!(
            platform_dir_under("cache", Some(root.clone())).unwrap(),
            root.join("cache")
        );
        assert_eq!(
            log_dir_under(None, Some(root.clone())).unwrap(),
            root.join("log")
        );
        let explicit = root.join("explicit-log");
        assert_eq!(
            log_dir_under(Some(explicit.clone()), Some(root.clone())).unwrap(),
            explicit
        );
        assert!(platform_dir_under("invalid_type", Some(root.clone())).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn registry_dir_prefers_the_data_root_then_the_home() {
        // Absolute on every platform, never created.
        let root = std::env::temp_dir().join("meshy-dcc-paths-registry-test");
        let home = root.join("home");
        let data = root.join("data");
        assert_eq!(
            registry_dir_under(Some(data.clone()), Some(home.clone())).unwrap(),
            data.join("registry")
        );
        assert_eq!(
            registry_dir_under(None, Some(home.clone())).unwrap(),
            home.join(".meshy-dcc").join("registry")
        );
    }

    #[test]
    fn registry_dir_refuses_relative_or_missing_roots() {
        let home = std::env::temp_dir().join("meshy-dcc-paths-registry-test");
        for (data, home) in [
            (Some(PathBuf::from("relative-data")), Some(home)),
            (None, Some(PathBuf::from("relative-home"))),
            (None, None),
        ] {
            let error = registry_dir_under(data, home).unwrap_err();
            assert!(matches!(error, FilesystemError::RegistryDirUnresolved(_)));
            assert!(error.to_string().contains(ENV_REGISTRY_DIR), "{error}");
        }
    }

    #[test]
    fn transition_pairs_only_the_user_and_legacy_registries() {
        let user = PathBuf::from("/home/a/.meshy-dcc/registry");
        let legacy = PathBuf::from("/tmp/x/meshy-dcc-registry");
        let peer =
            |primary: &str| transition_peer(Path::new(primary), Some(user.clone()), legacy.clone());
        assert_eq!(peer("/home/a/.meshy-dcc/registry"), Some(legacy.clone()));
        assert_eq!(peer("/home/a/.meshy-dcc/registry/"), Some(legacy.clone()));
        assert_eq!(peer("/tmp/x/meshy-dcc-registry"), Some(user.clone()));
        assert_eq!(peer("/pinned/registry"), None);
        assert_eq!(transition_peer(&user, None, legacy.clone()), None);
        assert_eq!(
            transition_peer(&legacy, Some(legacy.clone()), legacy.clone()),
            None
        );
    }

    /// A registry passed in its resolved spelling still pairs with the
    /// registry its default spelling names, before and after it exists.
    #[cfg(unix)]
    #[test]
    fn transition_pairs_registries_reached_through_a_symlink() {
        let root =
            std::env::temp_dir().join(format!("meshy-dcc-paths-link-{}", std::process::id()));
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let user = link.join("home").join(".meshy-dcc").join("registry");
        let legacy = link.join("tmp").join(LEGACY_REGISTRY_DIR_NAME);
        let peer = |primary: &Path| transition_peer(primary, Some(user.clone()), legacy.clone());

        for created in [false, true] {
            if created {
                std::fs::create_dir_all(&user).unwrap();
                std::fs::create_dir_all(&legacy).unwrap();
            }
            let real_user = real.join("home").join(".meshy-dcc").join("registry");
            let real_legacy = real.join("tmp").join(LEGACY_REGISTRY_DIR_NAME);
            assert_eq!(peer(&real_user), Some(legacy.clone()), "created={created}");
            assert_eq!(peer(&real_legacy), Some(user.clone()), "created={created}");
            assert_eq!(peer(&user), Some(legacy.clone()), "created={created}");
            assert_eq!(peer(&real.join("pinned")), None, "created={created}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// macOS: `/tmp` is a symlink to `/private/tmp` (and `/var` to
    /// `/private/var`), so a resolved temp or home path is the same directory.
    #[cfg(target_os = "macos")]
    #[test]
    fn transition_pairs_tmp_with_private_tmp() {
        let id = format!("meshy-dcc-paths-never-created-{}", std::process::id());
        let user = Path::new("/tmp").join(&id).join("home/.meshy-dcc/registry");
        let legacy = Path::new("/tmp")
            .join(&id)
            .join("T")
            .join(LEGACY_REGISTRY_DIR_NAME);
        let private = Path::new("/private/tmp").join(&id);
        assert_eq!(
            transition_peer(
                &private.join("home/.meshy-dcc/registry"),
                Some(user.clone()),
                legacy.clone()
            ),
            Some(legacy.clone())
        );
        assert_eq!(
            transition_peer(
                &private.join("T").join(LEGACY_REGISTRY_DIR_NAME),
                Some(user.clone()),
                legacy
            ),
            Some(user)
        );
        assert!(!Path::new("/tmp").join(&id).exists());
    }

    #[test]
    fn windows_paths_compare_without_case_or_verbatim_prefix() {
        let same = |left: &str, right: &str| fold_windows_path(left) == fold_windows_path(right);
        assert!(same(
            r"\\?\C:\Users\A\.meshy-dcc\registry",
            r"c:\users\a\.meshy-dcc\registry\"
        ));
        assert!(same(r"C:/Users/A/AppData", r"c:\users\a\appdata"));
        assert!(same(r"\\?\UNC\server\share\reg", r"\\Server\Share\reg"));
        assert!(!same(r"C:\Users\A\registry", r"D:\Users\A\registry"));
    }

    #[cfg(windows)]
    #[test]
    fn transition_pairs_windows_spellings_of_one_registry() {
        let user = PathBuf::from(r"C:\Users\A\.meshy-dcc\registry");
        let legacy = PathBuf::from(r"C:\Users\A\AppData\Local\Temp\meshy-dcc-registry");
        assert_eq!(
            transition_peer(
                Path::new(r"\\?\c:\users\a\.meshy-dcc\registry"),
                Some(user.clone()),
                legacy.clone()
            ),
            Some(legacy.clone())
        );
        assert_eq!(
            transition_peer(
                Path::new(r"c:\USERS\a\appdata\local\temp\meshy-dcc-registry"),
                Some(user.clone()),
                legacy
            ),
            Some(user)
        );
    }

    #[test]
    fn test_get_platform_dir_invalid() {
        let result = get_platform_dir("invalid_type");
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            FilesystemError::UnknownDirType(_)
        ));
    }

    #[test]
    fn test_get_platform_dir_empty_type() {
        assert!(get_platform_dir("").is_err());
    }

    #[test]
    fn test_get_config_dir() {
        assert!(get_config_dir().is_ok());
    }

    #[test]
    fn test_get_data_dir() {
        assert!(get_data_dir().is_ok());
    }

    #[test]
    fn test_get_log_dir() {
        let result = get_log_dir();
        assert!(result.is_ok());
        let path = result.unwrap();
        assert!(path.contains("log"));
    }

    #[test]
    fn test_get_tools_dir() {
        let result = get_tools_dir("maya");
        assert!(result.is_ok());
        let path = result.unwrap();
        assert!(path.contains("maya"));
        assert!(path.contains("actions"));
    }

    #[test]
    fn test_get_tools_dir_different_dccs() {
        for dcc in &["blender", "houdini", "3dsmax", "unreal"] {
            let result = get_tools_dir(dcc);
            assert!(result.is_ok(), "Failed for dcc={dcc}");
            assert!(result.unwrap().contains(dcc));
        }
    }

    #[test]
    fn test_path_to_string_basic() {
        let p = PathBuf::from("/some/path");
        let s = path_to_string(&p);
        assert!(s.contains("some"));
        assert!(s.contains("path"));
    }

    #[test]
    fn test_path_to_string_empty() {
        let p = PathBuf::from("");
        let s = path_to_string(&p);
        assert_eq!(s, "");
    }

    #[test]
    fn test_filesystem_error_display() {
        let err = FilesystemError::UnknownDirType("foo".to_string());
        assert_eq!(err.to_string(), "Unknown directory type: foo");

        let err = FilesystemError::PlatformDirNotFound("data".to_string());
        assert_eq!(err.to_string(), "Cannot determine data directory");
    }

    #[test]
    fn test_filesystem_error_io_display() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file missing");
        let fs_err = FilesystemError::Io(io_err);
        assert!(fs_err.to_string().contains("Filesystem I/O error"));
    }

    #[test]
    fn test_filesystem_error_source() {
        use std::error::Error;

        let io_err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let fs_err = FilesystemError::Io(io_err);
        assert!(fs_err.source().is_some());

        let no_source = FilesystemError::UnknownDirType("x".to_string());
        assert!(no_source.source().is_none());
    }

    #[test]
    fn test_filesystem_error_from_io() {
        let io_err = std::io::Error::other("other");
        let fs_err: FilesystemError = io_err.into();
        assert!(matches!(fs_err, FilesystemError::Io(_)));
    }
}
