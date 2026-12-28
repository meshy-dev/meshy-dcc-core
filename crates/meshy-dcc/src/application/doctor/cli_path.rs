//! Report competing command paths without executing any of them.
use std::path::{Path, PathBuf};

use meshy_dcc_updater::{package_manager, sha256_file};
use semver::Version;
use serde_json::{Value, json};

pub fn diagnose() -> Option<Value> {
    let path = std::env::var_os("PATH")?;
    let current = meshy_dcc_updater::current_exe().ok()?;
    inspect(std::env::split_paths(&path), &current)
}

fn inspect(dirs: impl IntoIterator<Item = PathBuf>, current: &Path) -> Option<Value> {
    let current = current.canonicalize().ok()?;
    let mut seen = std::collections::HashSet::new();
    let mut paths = Vec::new();
    let mut seen_servers = std::collections::HashSet::new();
    let mut orphaned_servers = Vec::new();
    let server_name = format!("meshy-dcc-server{}", std::env::consts::EXE_SUFFIX);
    #[cfg(windows)]
    let names = [
        "meshy-dcc.com",
        "meshy-dcc.exe",
        "meshy-dcc.bat",
        "meshy-dcc.cmd",
        "meshy-dcc.ps1",
    ];
    #[cfg(not(windows))]
    let names = ["meshy-dcc"];
    for dir in dirs {
        // npm can put several wrappers for one installation in the same directory.
        let Some(path) = names
            .iter()
            .map(|name| dir.join(name))
            .find(|p| executable(p))
        else {
            // A failed cleanup can leave only the legacy gateway entry point.
            // Hosts can still launch it, but it cannot shadow the CLI.
            let server = dir.join(&server_name);
            if executable(&server)
                && let Ok(real) = server.canonicalize()
                && seen_servers.insert(real.clone())
            {
                orphaned_servers.push(json!({"path": server, "version": version_of(&real)}));
            }
            continue;
        };
        let Ok(real) = path.canonicalize() else {
            continue;
        };
        let real = npm_target(&real).unwrap_or(real);
        if seen.insert(real.clone()) {
            paths.push((path, real));
        }
    }
    if paths.is_empty() && orphaned_servers.is_empty() {
        return None;
    }
    let first = paths.first().map(|(path, _)| path.clone());
    // Also cover an explicit invocation of the newer CLI from outside PATH.
    if seen.insert(current.clone()) {
        paths.push((current.clone(), current.clone()));
    }
    if paths.len() < 2 && orphaned_servers.is_empty() {
        return None;
    }
    let copies: Vec<_> = paths
        .iter()
        .map(|(path, real)| {
            let version = if *real == current {
                Some(env!("CARGO_PKG_VERSION").to_owned())
            } else {
                version_of(real)
            };
            json!({"path": path, "version": version, "running": *real == current})
        })
        .collect();
    let version = |copy: &Value| Version::parse(copy["version"].as_str()?).ok();
    let older_first = version(&copies[0]).and_then(|first| {
        copies.get(1)?;
        let others = &copies[1..];
        if others.iter().filter_map(version).any(|v| v > first) {
            Some(true)
        } else {
            others
                .iter()
                .all(|copy| version(copy).is_some())
                .then_some(false)
        }
    });
    let mut hints = Vec::new();
    if older_first == Some(true) {
        hints.push("PATH selects an older meshy-dcc first. Move the newer folder ahead of it or upgrade the first copy with its installer. Restart terminals and agents.");
    } else if copies.len() > 1 {
        hints.push("Multiple meshy-dcc copies found. Check the first PATH entry below, put the preferred folder first and restart terminals and agents.");
    }
    if !orphaned_servers.is_empty() {
        hints.push("A meshy-dcc-server without its CLI is still on PATH. Close old processes and rerun setup, or check the listed server with its installer before restarting connected apps.");
    }
    Some(json!({
        "first": first, "copies": copies, "older_first": older_first,
        "orphaned_servers": orphaned_servers, "hint": hints.join(" "),
    }))
}

fn executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    meta.is_file()
}

// Match the optional dependency selected by npm/meshy-dcc/bin/meshy-dcc.js.
const NPM_PLATFORM: &str = if cfg!(windows) {
    "@meshy-ai/meshy-dcc-win32-x64"
} else if cfg!(target_os = "macos") {
    "@meshy-ai/meshy-dcc-darwin-arm64"
} else {
    "@meshy-ai/meshy-dcc-linux-x64"
};

fn npm_target(path: &Path) -> Option<PathBuf> {
    let package = match path.file_name()?.to_str()? {
        "meshy-dcc.js" => path.parent()?.parent()?.to_owned(),
        "meshy-dcc.cmd" | "meshy-dcc.ps1" => {
            let dir = path.parent()?;
            if dir.ends_with(".bin") {
                dir.parent()?.join("meshy-dcc")
            } else {
                dir.join("node_modules/meshy-dcc")
            }
        }
        _ => return None,
    };
    // npm may hoist the platform dependency next to the wrapper.
    [package.join("node_modules"), package.parent()?.to_owned()]
        .into_iter()
        .map(|dir| {
            dir.join(NPM_PLATFORM)
                .join("bin")
                .join(format!("meshy-dcc{}", std::env::consts::EXE_SUFFIX))
        })
        .find(|exe| {
            exe.is_file()
                && package_manager::read_marker_for(exe)
                    .is_some_and(|m| m.manager == "npm" && m.distribution == "meshy-dcc")
        })?
        .canonicalize()
        .ok()
}

fn version_of(path: &Path) -> Option<String> {
    if let Some(marker) = package_manager::read_marker_for(path)
        && marker.distribution == "meshy-dcc"
    {
        return Some(marker.version);
    }
    // Earlier standalone releases have no version resource or receipt.
    if path.metadata().ok()?.len() > 256 * 1024 * 1024 {
        return None;
    }
    let hash = sha256_file(path).ok()?;
    let releases: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../../packaging/legacy-releases.json"
    ))
    .ok()?;
    releases
        .iter()
        .find(|r| r["cli"] == hash || r["server"] == hash || r["macos"] == hash)?["version"]
        .as_str()
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn lists_cli_in_path_order_without_running_unknown_programs() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("old");
        let new = root.path().join("new");
        for bin in [&old, &new] {
            fs::create_dir(bin).unwrap();
            let file = bin.join(format!("meshy-dcc{}", std::env::consts::EXE_SUFFIX));
            fs::write(&file, "unknown").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let exe = new.join(format!("meshy-dcc{}", std::env::consts::EXE_SUFFIX));
        let scan = || inspect([old.clone(), old.clone(), new.clone()], &exe).unwrap();
        assert_eq!(scan()["copies"].as_array().unwrap().len(), 2);
        assert_eq!(scan()["older_first"], Value::Null);
        fs::write(old.join(package_manager::MARKER_FILE_NAME), json!({
            "schema_version": 1, "manager": "npm", "distribution": "meshy-dcc", "version": "0.2.0"
        }).to_string()).unwrap();
        let finding = scan();
        assert_eq!(finding["older_first"], true);
        assert_eq!(finding["copies"][0]["version"], "0.2.0");
        assert!(finding["hint"].as_str().unwrap().contains("PATH"));
        assert!(inspect([new.clone(), new], &exe).is_none());
    }

    #[test]
    fn reports_a_leftover_server_separately_from_cli_resolution() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("old");
        fs::create_dir(&old).unwrap();
        let server = old.join(format!("meshy-dcc-server{}", std::env::consts::EXE_SUFFIX));
        let exe = root
            .path()
            .join(format!("meshy-dcc{}", std::env::consts::EXE_SUFFIX));
        for file in [&server, &exe] {
            fs::write(file, "unknown").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let finding = inspect([old.clone(), old.clone(), root.path().into()], &exe).unwrap();
        assert_eq!(finding["first"], json!(exe));
        assert_eq!(finding["copies"].as_array().unwrap().len(), 1);
        assert_eq!(finding["older_first"], Value::Null);
        assert_eq!(
            finding["orphaned_servers"],
            json!([{"path": server, "version": null}])
        );
        assert!(finding["hint"].as_str().unwrap().contains("server"));
        assert!(inspect([old], &exe).unwrap()["first"].is_null());
    }

    #[test]
    fn npm_wrapper_and_its_platform_binary_count_once_per_prefix() {
        let root = tempfile::tempdir().unwrap();
        let install = |prefix: &str| {
            let bin = root.path().join(prefix);
            let package = bin.join("node_modules/meshy-dcc");
            let platform = package.join("node_modules").join(NPM_PLATFORM).join("bin");
            fs::create_dir_all(&platform).unwrap();
            let exe = platform.join(format!("meshy-dcc{}", std::env::consts::EXE_SUFFIX));
            fs::write(&exe, "native").unwrap();
            fs::write(platform.join(package_manager::MARKER_FILE_NAME), r#"{"schema_version":1,"distribution":"meshy-dcc","manager":"npm","version":"0.4.0"}"#).unwrap();
            #[cfg(windows)]
            fs::write(bin.join("meshy-dcc.cmd"), "wrapper").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::{PermissionsExt, symlink};
                let js = package.join("bin/meshy-dcc.js");
                fs::create_dir_all(js.parent().unwrap()).unwrap();
                fs::write(&js, "wrapper").unwrap();
                fs::set_permissions(&js, fs::Permissions::from_mode(0o755)).unwrap();
                symlink(js, bin.join("meshy-dcc")).unwrap();
            }
            (bin, exe)
        };
        let (one, exe) = install("one");
        assert!(inspect([one.clone()], &exe).is_none());
        let (two, _) = install("two");
        let scan = inspect([two.clone(), one], &exe).unwrap();
        assert_eq!(scan["copies"].as_array().unwrap().len(), 2);
        assert!(Path::new(scan["first"].as_str().unwrap()).starts_with(two));
        assert_eq!(scan["copies"][1]["running"], true);
    }
}
