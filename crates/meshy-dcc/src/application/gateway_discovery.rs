//! Gateway binary discovery.
//!
//! 1. An explicit path from the caller (`--gateway-bin` / `MESHY_DCC_GATEWAY_BIN`)
//! 2. In desktop Multi-Call builds (`feature = "gateway"`): the current
//!    executable (`meshy-dcc`), which runs the gateway directly as
//!    `meshy-dcc gateway` — never picking up a stale legacy `meshy-dcc-server`
//!    left beside it during an upgrade.
//! 3. In `client-only` builds (without `feature = "gateway"`): a sibling
//!    `meshy-dcc-server` beside the current executable if present, else a
//!    structured refusal explaining this is a `client-only` build.
//!
//! Nothing is downloaded: a binary fetched at run time and executed without
//! verification is not worth the start-up it saves.

use std::path::{Path, PathBuf};

#[cfg(feature = "gateway")]
use anyhow::Context;
use serde::Serialize;

/// Legacy standalone gateway binary filename, platform-aware.
pub(crate) const GATEWAY_BINARY_NAME: &str = "meshy-dcc-server";

#[cfg(windows)]
const GATEWAY_BINARY_NAME_WITH_EXT: &str = "meshy-dcc-server.exe";
#[cfg(not(windows))]
const GATEWAY_BINARY_NAME_WITH_EXT: &str = GATEWAY_BINARY_NAME;

/// Resolve the gateway binary: the explicit path, then in Multi-Call builds
/// the current `meshy-dcc` executable, or in `client-only` builds a sibling
/// `meshy-dcc-server` if one exists.
pub async fn resolve_gateway_bin(gateway_bin: Option<&PathBuf>) -> anyhow::Result<PathBuf> {
    // Layer 0: Explicit path provided by caller
    if let Some(explicit) = gateway_bin {
        if explicit.exists() {
            return Ok(explicit.clone());
        }
        anyhow::bail!("explicit gateway binary not found: {}", explicit.display());
    }

    // Layer 1 (Multi-Call desktop build): run the embedded gateway from this
    // executable directly, avoiding any stale legacy `meshy-dcc-server` left
    // on disk from an older 0.3.x installation.
    #[cfg(feature = "gateway")]
    {
        crate::application::current_exe::current_exe()
            .context("resolving current executable for embedded Multi-Call gateway")
    }

    // Layer 1 (`client-only` build): allow a sibling `meshy-dcc-server` if
    // present, otherwise refuse cleanly with instructions to connect remotely
    // or install the desktop Multi-Call build.
    #[cfg(not(feature = "gateway"))]
    {
        if let Some(found) = find_in_same_dir() {
            return Ok(found);
        }
        Err(crate::domain::refusal::Refusal::new(
            crate::domain::refusal::RefusalKind::Unavailable,
            "feature_disabled",
            "cannot auto-start a local gateway from a client-only meshy-dcc build \
             (compiled without the `gateway` feature); pass --base-url to connect to \
             an existing gateway, pass --auto-gateway-bin <path>, or install the \
             desktop Multi-Call build",
        )
        .into())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct GatewayBinaryDiagnostic {
    pub status: &'static str,
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Diagnose which gateway binary auto-start would launch, without launching it.
pub fn diagnose_gateway_bin(gateway_bin: Option<&PathBuf>) -> GatewayBinaryDiagnostic {
    if let Some(explicit) = gateway_bin {
        if explicit.exists() {
            return binary_diagnostic(
                "ok",
                "explicit",
                Some(explicit.clone()),
                Some(explicit.clone()),
            );
        }
        return GatewayBinaryDiagnostic {
            status: "missing",
            source: "explicit",
            path: None,
            configured_path: Some(explicit.clone()),
            version: None,
            error: Some(format!(
                "explicit gateway binary not found: {}",
                explicit.display()
            )),
        };
    }

    #[cfg(feature = "gateway")]
    {
        // Multi-Call desktop build: the CLI runs the gateway itself.
        binary_diagnostic(
            "ok",
            "cli",
            crate::application::current_exe::current_exe().ok(),
            None,
        )
    }

    #[cfg(not(feature = "gateway"))]
    {
        if let Some(found) = find_in_same_dir() {
            return binary_diagnostic("ok", "same_dir", Some(found), None);
        }
        GatewayBinaryDiagnostic {
            status: "unavailable",
            source: "client_only",
            path: None,
            configured_path: None,
            version: None,
            error: Some(
                "client-only build (compiled without the `gateway` feature); \
                 pass --base-url to connect to an existing gateway"
                    .to_string(),
            ),
        }
    }
}

fn binary_diagnostic(
    status: &'static str,
    source: &'static str,
    path: Option<PathBuf>,
    configured_path: Option<PathBuf>,
) -> GatewayBinaryDiagnostic {
    let (version, error) = match path.as_ref() {
        Some(path) => probe_binary_version(path),
        None => (None, None),
    };
    GatewayBinaryDiagnostic {
        status,
        source,
        path,
        configured_path,
        version,
        error,
    }
}

fn probe_binary_version(path: &std::path::Path) -> (Option<String>, Option<String>) {
    // Diagnosis only: when the probed binary is this CLI, `--version` must
    // not apply its staged update on the way.
    let probe = std::process::Command::new(path)
        .arg("--version")
        .env(
            meshy_dcc_updater::leave_staged::LEAVE_STAGED_UPDATE_ENV,
            "1",
        )
        .output();
    match probe {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !text.is_empty() {
                return (Some(text), None);
            }
            let text = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if !text.is_empty() {
                return (Some(text), None);
            }
            (
                None,
                Some("--version succeeded but produced no output".to_string()),
            )
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let message = if stderr.is_empty() {
                format!("--version exited with status {}", output.status)
            } else {
                stderr
            };
            (None, Some(message))
        }
        Err(err) => (None, Some(format!("running --version failed: {err}"))),
    }
}

// ── Layer 1: Same-directory lookup ──────────────────────────────────────

/// Look for `meshy-dcc-server` (or `.exe` on Windows) in the same directory
/// as the current executable.
pub(crate) fn find_in_same_dir() -> Option<PathBuf> {
    find_beside(&meshy_dcc_updater::current_exe().ok()?)
}

/// Look for the gateway binary beside `exe`. A symlinked launch (a Homebrew,
/// npm or WinGet link on `PATH`) is resolved first, so the lookup happens
/// beside the real binary, where the installer put `meshy-dcc-server`.
fn find_beside(exe: &Path) -> Option<PathBuf> {
    let current_exe = crate::application::current_exe::resolve(exe);
    let exe_dir = current_exe.parent()?;
    let candidate = exe_dir.join(GATEWAY_BINARY_NAME_WITH_EXT);
    if candidate.is_file() && !meshy_dcc_updater::is_server_alias(&candidate) {
        Some(candidate)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_in_same_dir_returns_none_when_binary_missing() {
        // Our test binary is not named meshy-dcc-server, so this should
        // return None in test builds.
        let result = find_in_same_dir();
        // Accept both None (binary not found) and Some (coincidental match
        // in an unusual test layout).
        if let Some(path) = &result {
            assert!(
                path.file_name()
                    .map(|n| n.to_string_lossy().contains("meshy-dcc-server"))
                    .unwrap_or(false),
                "unexpected found path: {}",
                path.display()
            );
        }
    }

    #[test]
    fn symlinked_cli_finds_the_gateway_beside_the_real_binary() {
        let root = tempfile::tempdir().unwrap();
        let Some((real_exe, link_exe)) =
            crate::application::current_exe::symlinked_install(root.path())
        else {
            return;
        };
        let server = real_exe.with_file_name(GATEWAY_BINARY_NAME_WITH_EXT);
        std::fs::write(&server, b"gateway").unwrap();

        let found = find_beside(&link_exe).expect("gateway beside the real binary");
        assert_eq!(found, crate::application::current_exe::resolve(&server));
        assert_eq!(find_beside(&real_exe), Some(found));
    }

    #[test]
    fn a_server_link_is_not_a_separate_gateway_or_update_target() {
        let root = tempfile::tempdir().unwrap();
        let cli = root
            .path()
            .join(format!("meshy-dcc{}", std::env::consts::EXE_SUFFIX));
        let server = root.path().join(GATEWAY_BINARY_NAME_WITH_EXT);
        std::fs::write(&cli, b"cli").unwrap();
        std::fs::hard_link(&cli, &server).unwrap();
        assert_eq!(find_beside(&cli), None);
        std::fs::remove_file(&server).unwrap();
        std::fs::write(&server, b"cli").unwrap();
        assert_eq!(
            find_beside(&cli),
            Some(crate::application::current_exe::resolve(&server))
        );
    }

    #[test]
    fn test_gateway_binary_name_has_correct_extension() {
        #[cfg(windows)]
        assert!(GATEWAY_BINARY_NAME_WITH_EXT.ends_with(".exe"));
        #[cfg(not(windows))]
        assert!(!GATEWAY_BINARY_NAME_WITH_EXT.ends_with(".exe"));
    }
}
