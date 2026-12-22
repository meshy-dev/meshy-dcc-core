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

/// [`user_registry_dir`] ignoring the environment, which is what a gateway the
/// OS starts at sign-in uses: `~/.meshy-dcc/registry`.
///
/// # Errors
/// [`FilesystemError::RegistryDirUnresolved`] when the home is relative or
/// cannot be found.
pub fn home_registry_dir() -> Result<PathBuf, FilesystemError> {
    registry_dir_under(None, user_home())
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
///
/// The legacy registry is returned only while it belongs to this user (see
/// [`read_transition_file`]); otherwise it is ignored and a warning is
/// logged once.
#[must_use]
pub fn transition_registry_dir(primary: &Path) -> Option<PathBuf> {
    let legacy = legacy_registry_dir();
    let peer = transition_peer(primary, user_registry_dir().ok(), legacy.clone())?;
    if peer == legacy && !legacy_registry_readable(&legacy) {
        return None;
    }
    Some(peer)
}

/// Read the file `path` of the legacy registry `root`
/// ([`transition_registry_dir`]); `path` must name a file below `root`.
///
/// On Unix the file is opened one path component at a time, each through the
/// directory handle opened before it and without following a symlink below
/// `root`. Every handle, `root` included, must belong to the current user and
/// must not be writable by the group or others (a sticky bit does not change
/// that), and the content is read from the last handle. The checks and the
/// read therefore concern the same file even when an entry on the way is
/// replaced meanwhile, and no path is handed on to be opened again. On Windows
/// the legacy registry is read only under the user's own profile (see
/// [`transition_registry_dir`]), and the content comes from the one handle
/// opened here.
///
/// # Errors
/// `NotFound` when a part is missing. `PermissionDenied` for any other error
/// while opening or checking a part (one not private to this user, a symlink
/// below `root`, a symlink loop, something other than a directory where one is
/// expected), and when `path` is not a regular file below `root`. Only an
/// error while reading the opened and checked file, such as content that is
/// not UTF-8, comes back as it is.
pub fn read_transition_file(root: &Path, path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    #[cfg(unix)]
    let mut file = open_private(root, path, current_uid())?;
    #[cfg(not(unix))]
    let mut file = {
        if path.strip_prefix(root).is_err() {
            return Err(not_private(path));
        }
        std::fs::File::open(path).map_err(|err| not_checked(err, path))?
    };
    if !file.metadata()?.is_file() {
        return Err(not_private(path));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(content)
}

fn not_private(part: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!("{} is not private to this user", part.display()),
    )
}

/// `err`, raised while opening or checking `part`, as [`read_transition_file`]
/// reports it: a missing part stays `NotFound`; anything else means the part
/// cannot be trusted.
fn not_checked(err: std::io::Error, part: &Path) -> std::io::Error {
    match err.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => err,
        _ => std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} cannot be checked: {err}", part.display()),
        ),
    }
}

/// The legacy registry `dir` may be read; logs a warning once when it exists
/// but may not.
fn legacy_registry_readable(dir: &Path) -> bool {
    static WARNED: std::sync::Once = std::sync::Once::new();
    if !dir.exists() {
        return true;
    }
    #[cfg(unix)]
    let reason = open_private(dir, dir, current_uid())
        .err()
        .map(|err| err.to_string());
    #[cfg(windows)]
    let reason = (!under_user_home(dir, user_home().as_deref()))
        .then(|| "it is outside this user's profile".to_string());
    #[cfg(not(any(unix, windows)))]
    let reason = Some("this platform cannot check its owner".to_string());
    let Some(reason) = reason else {
        return true;
    };
    WARNED.call_once(|| {
        tracing::warn!("ignoring the previous registry {}: {reason}", dir.display());
    });
    false
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// `path`, below `root` or `root` itself, opened as described in
/// [`read_transition_file`]: `root` as given, then each component of `path`
/// below it through the handle of its directory, without following symlinks.
/// Every handle must be owned by `uid` and not writable by the group or
/// others.
#[cfg(unix)]
fn open_private(root: &Path, path: &Path, uid: u32) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let check = |file: &std::fs::File, part: &Path| {
        let meta = file.metadata().map_err(|err| not_checked(err, part))?;
        if meta.uid() == uid && meta.mode() & 0o022 == 0 {
            Ok(())
        } else {
            Err(not_private(part))
        }
    };
    let rest = path.strip_prefix(root).map_err(|_| not_private(path))?;
    let mut handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(root)
        .map_err(|err| not_checked(err, root))?;
    check(&handle, root)?;
    let mut part = root.to_path_buf();
    let mut names = rest.components().peekable();
    while let Some(component) = names.next() {
        let std::path::Component::Normal(name) = component else {
            return Err(not_private(path));
        };
        part.push(name);
        let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| not_private(&part))?;
        // O_NONBLOCK keeps a FIFO from blocking the open; it is refused below.
        let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        if names.peek().is_some() {
            flags |= libc::O_DIRECTORY;
        }
        #[cfg(test)]
        tests::before_open(&part);
        // SAFETY: `handle` is an open directory and `name` a NUL-terminated
        // single component; a non-negative result is a descriptor we own.
        let fd = unsafe { libc::openat(handle.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(not_checked(std::io::Error::last_os_error(), &part));
        }
        // SAFETY: `fd` was just opened and nothing else owns it.
        handle = unsafe { std::fs::File::from_raw_fd(fd) };
        check(&handle, &part)?;
    }
    Ok(handle)
}

/// `dir` lies under `home`, compared like [`transition_peer`] compares.
#[cfg(windows)]
fn under_user_home(dir: &Path, home: Option<&Path>) -> bool {
    home.is_some_and(|home| comparable_path(dir).starts_with(comparable_path(home)))
}

/// The user's home, from the environment first.
#[must_use]
pub fn user_home() -> Option<PathBuf> {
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

    /// The previous registry and what is read from it must belong to this
    /// user and be writable by nobody else. The registry itself may be
    /// reached through a symlink to such a directory; nothing below it may be
    /// a symlink.
    #[cfg(unix)]
    #[test]
    fn previous_registry_reads_need_private_paths_of_this_user() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let chmod = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let denied = |result: std::io::Result<String>| {
            result.is_err_and(|err| err.kind() == std::io::ErrorKind::PermissionDenied)
        };
        let root = tempfile_dir("trust");
        let registry = root.join("registry");
        let plans = registry.join("launch-plans");
        let plan = plans.join("blender.json");
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(&plan, "{\"plan\":1}").unwrap();
        for dir in [&root, &registry, &plans] {
            chmod(dir, 0o755);
        }
        chmod(&plan, 0o644);
        let uid = std::fs::metadata(&registry).unwrap().uid();

        assert!(open_private(&registry, &registry, uid).is_ok());
        assert_eq!(
            read_transition_file(&registry, &plan).unwrap(),
            "{\"plan\":1}"
        );
        // Owned by another user.
        assert!(open_private(&registry, &plan, uid + 1).is_err());
        assert!(open_private(&registry, &registry, uid + 1).is_err());
        // Writable by the group or others, sticky or not.
        for (path, open) in [
            (&registry, 0o777),
            (&registry, 0o1777),
            (&registry, 0o775),
            (&plans, 0o757),
            (&plan, 0o666),
            (&plan, 0o664),
        ] {
            let private = if path == &plan { 0o644 } else { 0o755 };
            chmod(path, open);
            assert!(
                denied(read_transition_file(&registry, &plan)),
                "{} {open:o}",
                path.display()
            );
            chmod(path, private);
        }
        // Missing, not a file, or outside the registry.
        assert_eq!(
            read_transition_file(&registry, &plans.join("maya.json"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(denied(read_transition_file(&registry, &plans)));
        assert!(denied(read_transition_file(&registry, &root)));
        assert!(denied(read_transition_file(
            &registry,
            &plans.join("..").join("launch-plans").join("blender.json")
        )));

        // The registry counts by the directory it resolves to.
        let open = root.join("open");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::write(open.join("blender.json"), "{}").unwrap();
        chmod(&open, 0o777);
        let linked_registry = root.join("linked-registry");
        std::os::unix::fs::symlink(&open, &linked_registry).unwrap();
        assert!(open_private(&linked_registry, &linked_registry, uid).is_err());
        let private = root.join("private");
        std::fs::create_dir_all(&private).unwrap();
        chmod(&private, 0o755);
        let linked_private = root.join("linked-private");
        std::os::unix::fs::symlink(&private, &linked_private).unwrap();
        assert!(open_private(&linked_private, &linked_private, uid).is_ok());
        // Below it, a symlink is refused, even to a private file in the
        // registry.
        let linked_plan = plans.join("maya.json");
        std::os::unix::fs::symlink(open.join("blender.json"), &linked_plan).unwrap();
        assert!(denied(read_transition_file(&registry, &linked_plan)));
        let inner_link = plans.join("unity.json");
        std::os::unix::fs::symlink(&plan, &inner_link).unwrap();
        assert!(denied(read_transition_file(&registry, &inner_link)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    type BeforeOpen = Box<dyn FnMut(&Path)>;

    #[cfg(unix)]
    thread_local! {
        static BEFORE_OPEN: std::cell::RefCell<Option<BeforeOpen>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Runs the hook a test set, after the directory holding `part` was
    /// opened and checked and before `part` is opened.
    #[cfg(unix)]
    pub(super) fn before_open(part: &Path) {
        let hook = BEFORE_OPEN.with(|hook| hook.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook(part);
            BEFORE_OPEN.with(|slot| *slot.borrow_mut() = Some(hook));
        }
    }

    #[cfg(unix)]
    fn on_before_open(hook: impl FnMut(&Path) + 'static) {
        BEFORE_OPEN.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    /// Replacing a directory entry after the directory above it was checked
    /// changes neither what is checked nor what is read: the read either
    /// continues in the directory already opened or refuses the replacement.
    #[cfg(unix)]
    #[test]
    fn previous_registry_reads_survive_a_replaced_entry() {
        use std::os::unix::fs::PermissionsExt;
        let chmod = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let root = tempfile_dir("swap");
        let registry = root.join("registry");
        let plans = registry.join("launch-plans");
        let plan = plans.join("blender.json");
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(&plan, "trusted").unwrap();
        for dir in [&root, &registry, &plans] {
            chmod(dir, 0o755);
        }
        chmod(&plan, 0o644);
        // Somewhere anyone could have written.
        let open = root.join("open");
        std::fs::create_dir_all(open.join("launch-plans")).unwrap();
        std::fs::write(open.join("launch-plans/blender.json"), "replaced").unwrap();
        chmod(&open, 0o777);

        // `launch-plans` becomes a symlink to the open directory once the
        // registry was checked.
        let (from, moved) = (plans.clone(), root.join("moved-plans"));
        let target = open.join("launch-plans");
        on_before_open(move |part| {
            if part == from {
                std::fs::rename(&from, &moved).unwrap();
                std::os::unix::fs::symlink(&target, &from).unwrap();
            }
        });
        let read = read_transition_file(&registry, &plan);
        on_before_open(|_| {});
        assert_eq!(
            read.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        std::fs::remove_file(&plans).unwrap();
        std::fs::rename(root.join("moved-plans"), &plans).unwrap();

        // The registry itself is moved away and a symlink to the open
        // directory takes its place: the read stays in the registry opened.
        let (from, moved) = (registry.clone(), root.join("moved-registry"));
        let target = open.clone();
        on_before_open(move |part| {
            if part.file_name().is_some_and(|name| name == "launch-plans") && !moved.exists() {
                std::fs::rename(&from, &moved).unwrap();
                std::os::unix::fs::symlink(&target, &from).unwrap();
            }
        });
        let read = read_transition_file(&registry, &plan);
        on_before_open(|_| {});
        assert_eq!(read.unwrap(), "trusted");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    fn tempfile_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meshy-dcc-paths-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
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

    /// Windows reads the legacy registry only under the user's own profile.
    #[cfg(windows)]
    #[test]
    fn windows_reads_the_legacy_registry_only_under_the_user_profile() {
        let home = Path::new(r"C:\Users\A");
        for (dir, readable) in [
            (r"C:\Users\A\AppData\Local\Temp\meshy-dcc-registry", true),
            (r"c:\users\a\appdata\local\temp\meshy-dcc-registry", true),
            (r"C:\Windows\Temp\meshy-dcc-registry", false),
            (r"C:\Users\AB\Temp\meshy-dcc-registry", false),
        ] {
            assert_eq!(
                under_user_home(Path::new(dir), Some(home)),
                readable,
                "{dir}"
            );
        }
        assert!(!under_user_home(
            Path::new(r"C:\Users\A\Temp\meshy-dcc-registry"),
            None
        ));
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
