//! Best-effort local suggestions. The installer remains the authority on
//! whether a selected folder is a valid target.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::Serialize;
use serde_json::Value;

use super::receipt::{self, InstallReceipt};

mod hub_db;
#[cfg(test)]
mod tests;

#[derive(Serialize)]
pub struct Project {
    path: PathBuf,
    name: String,
    engine_version: Option<String>,
    last_modified_unix: u64,
    source: &'static str,
    installed: bool,
    installed_version: Option<String>,
}

struct Locations {
    config: Option<PathBuf>,
    unreal: Vec<PathBuf>,
    documents: Option<PathBuf>,
}

#[cfg(windows)]
const EDITOR: &str = "WindowsEditor";
#[cfg(not(windows))]
const EDITOR: &str = "MacEditor";

/// The caller provides a private scratch directory on demand and owns its cleanup.
pub fn discover<T: AsRef<Path>>(
    dcc_type: &str,
    tempdir: impl FnOnce() -> std::io::Result<T>,
) -> Vec<Project> {
    let config = dirs::config_dir();
    let unreal = if cfg!(windows) {
        vec![dirs::data_local_dir().map(|p| p.join("UnrealEngine"))]
    } else {
        vec![
            config.as_ref().map(|p| p.join("Epic/UnrealEngine")),
            dirs::home_dir().map(|p| p.join("Library/Preferences/UnrealEngine")),
        ]
    };
    let locations = Locations {
        config,
        unreal: unreal.into_iter().flatten().collect(),
        documents: dirs::document_dir(),
    };
    collect_in(dcc_type, &locations, receipt::list(), tempdir)
}

fn windows_key(path: &str) -> String {
    let path = path.replace('/', "\\");
    path.trim_start_matches(r"\\?\")
        .trim_end_matches('\\')
        .to_lowercase()
}

// Check each component before descending, including configuration parents.
// Never probe UNC shares, junctions, relative paths or parent traversals.
fn local(path: &Path) -> Option<fs::Metadata> {
    if !path.is_absolute() {
        return None;
    }
    let mut current = PathBuf::new();
    let mut result = None;
    for component in path.components() {
        current.push(component);
        match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Prefix(prefix)
                if matches!(
                    prefix.kind(),
                    std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
                ) =>
            {
                continue;
            }
            Component::Normal(_) => {}
            _ => return None,
        }
        let meta = current.symlink_metadata().ok()?;
        if meta.is_symlink() {
            return None;
        }
        #[cfg(windows)]
        if std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0 {
            return None;
        }
        result = Some(meta);
    }
    result
}

fn read(path: &Path) -> Option<String> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let meta = local(path)?;
    if !meta.is_file() || meta.len() > LIMIT {
        return None;
    }
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= LIMIT).then_some(text)
}

fn modified(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |t| t.as_secs())
}

type Projects = BTreeMap<String, Project>;

fn add<'a>(
    rows: &'a mut Projects,
    path: &Path,
    source: &'static str,
    timestamp: u64,
) -> Option<&'a mut Project> {
    let path: PathBuf = path.components().collect();
    let path = if cfg!(windows) {
        PathBuf::from(path.to_str()?.trim_start_matches(r"\\?\"))
    } else {
        path
    };
    if !local(&path)?.is_dir() {
        return None;
    }
    let name = path.file_name()?.to_str()?.to_owned();
    let key = if cfg!(windows) {
        windows_key(path.to_str()?)
    } else {
        path.to_str()?.trim_end_matches('/').to_owned()
    };
    let row = rows.entry(key).or_insert_with(|| Project {
        path,
        name,
        engine_version: None,
        last_modified_unix: 0,
        source,
        installed: false,
        installed_version: None,
    });
    row.last_modified_unix = timestamp.max(row.last_modified_unix);
    Some(row)
}

fn collect_in<T: AsRef<Path>>(
    dcc_type: &str,
    locations: &Locations,
    receipts: Vec<InstallReceipt>,
    tempdir: impl FnOnce() -> std::io::Result<T>,
) -> Vec<Project> {
    let mut rows = Projects::new();
    match (dcc_type, &locations.config) {
        ("unity", Some(base)) => {
            let folder = base.join("UnityHub");
            // Even an empty Hub 4 list supersedes the legacy cache.
            if let Some(current) = tempdir()
                .ok()
                .and_then(|scratch| hub_db::projects(&folder, scratch.as_ref()))
            {
                rows = current;
            } else {
                unity_json(&mut rows, &folder);
            }
        }
        ("godot", Some(base)) => godot(&mut rows, base),
        ("unreal", _) => unreal(&mut rows, locations),
        _ => {}
    }
    // Receipts are oldest first. Keep the latest installed version even
    // when the host no longer lists the project.
    for receipt in receipts {
        if receipt.dcc_type == dcc_type
            && let Some(path) = receipt.project
            && let Some(row) = add(&mut rows, &path, "receipt", receipt.installed_at)
        {
            row.installed = true;
            row.installed_version = Some(receipt.adapter_version);
        }
    }
    let mut rows: Vec<_> = rows.into_values().collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.last_modified_unix));
    rows.truncate(20);
    rows
}

fn unity_json(rows: &mut Projects, folder: &Path) {
    let Some(hub) =
        read(&folder.join("projects-v1.json")).and_then(|s| serde_json::from_str::<Value>(&s).ok())
    else {
        return;
    };
    let Some(items) = hub["data"].as_object() else {
        return;
    };
    for item in items.values().take(2048) {
        let Some(dir) = item["path"].as_str().map(Path::new) else {
            continue;
        };
        unity_project(
            rows,
            dir,
            item["title"].as_str(),
            item["version"].as_str(),
            item["lastModified"].as_u64(),
        );
    }
}

fn unity_project(
    rows: &mut Projects,
    dir: &Path,
    title: Option<&str>,
    version: Option<&str>,
    time: Option<u64>,
) {
    let Some(marker) =
        local(&dir.join("ProjectSettings/ProjectVersion.txt")).filter(fs::Metadata::is_file)
    else {
        return;
    };
    let timestamp = time.map_or_else(
        || modified(&marker),
        |n| if n >= 1_000_000_000_000 { n / 1000 } else { n },
    );
    if let Some(row) = add(rows, dir, "unity_hub", timestamp) {
        if let Some(name) = title.filter(|s| !s.trim().is_empty()) {
            row.name = name.to_owned();
        }
        row.engine_version = version.map(str::to_owned);
    }
}

fn godot(rows: &mut Projects, base: &Path) {
    let Some(text) = read(&base.join("Godot/projects.cfg")) else {
        return;
    };
    for section in text
        .lines()
        .filter_map(|s| s.trim().strip_prefix('[')?.strip_suffix(']'))
        .take(2048)
    {
        // An escaped drive root is C:::folder (the drive colon plus ::).
        let path = PathBuf::from(section.replace(":::", ":/").replace("::", "/"));
        let file = path.join("project.godot");
        if let Some(marker) = local(&file).filter(fs::Metadata::is_file)
            && let Some(row) = add(rows, &path, "godot", modified(&marker))
        {
            row.engine_version = read(&file).and_then(|text| {
                text.lines().find_map(|line| {
                    let version = line
                        .trim()
                        .strip_prefix("config/features=PackedStringArray(\"")?
                        .split_once('"')?
                        .0;
                    version.parse::<f32>().ok().map(|_| version.to_owned())
                })
            });
        }
    }
}

fn entries(path: &Path) -> Option<fs::ReadDir> {
    local(path).filter(fs::Metadata::is_dir)?;
    fs::read_dir(path).ok()
}

fn children(path: &Path) -> impl Iterator<Item = PathBuf> {
    entries(path)
        .into_iter()
        .flatten()
        .take(512)
        .flatten()
        .map(|e| e.path())
}

fn unreal(rows: &mut Projects, locations: &Locations) {
    let mut folders = BTreeSet::new();
    if let Some(documents) = &locations.documents {
        folders.insert(documents.join("Unreal Projects"));
    }
    for version in locations
        .unreal
        .iter()
        .flat_map(|root| children(root))
        .take(64)
    {
        let file = version
            .join("Saved/Config")
            .join(EDITOR)
            .join("EditorSettings.ini");
        let Some(text) = read(&file) else { continue };
        for line in text.lines().map(str::trim).take(8192) {
            if let Some(value) = line.strip_prefix("CreatedProjectPaths=") {
                folders.insert(PathBuf::from(value.trim_matches('"')));
            }
            if let Some(value) = line.strip_prefix("RecentlyOpenedProjectFiles=") {
                let (file, opened) = unreal_recent(value);
                if is_descriptor(file)
                    && let Some(folder) = file.parent()
                    && local(file).is_some_and(|m| m.is_file())
                {
                    unreal_project(rows, folder, opened);
                }
            }
        }
    }
    for folder in folders.iter().take(32).flat_map(|p| children(p)).take(2048) {
        unreal_project(rows, &folder, None);
    }
}

fn unreal_recent(value: &str) -> (&Path, Option<u64>) {
    let Some((file, rest)) = value
        .strip_prefix("(ProjectName=\"")
        .and_then(|s| s.split_once('"'))
    else {
        return (Path::new(value.trim_matches('"')), None);
    };
    let format = time::macros::format_description!("[year].[month].[day]-[hour].[minute].[second]");
    let opened = rest
        .strip_prefix(",LastOpenTime=")
        .and_then(|s| s.strip_suffix(')'))
        .and_then(|s| time::PrimitiveDateTime::parse(s, format).ok())
        .and_then(|t| u64::try_from(t.assume_utc().unix_timestamp()).ok());
    (Path::new(file), opened)
}

fn is_descriptor(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("uproject"))
}

// If the listing is incomplete we cannot establish uniqueness.
fn unique_descriptor(folder: &Path) -> Option<PathBuf> {
    let mut found = None;
    for (index, entry) in entries(folder)?.enumerate() {
        if index >= 512 {
            return None;
        }
        let path = entry.ok()?.path();
        if is_descriptor(&path) && found.replace(path).is_some() {
            return None;
        }
    }
    found
}

fn unreal_project(rows: &mut Projects, folder: &Path, opened: Option<u64>) {
    let Some(file) = unique_descriptor(folder) else {
        return;
    };
    let Some(descriptor) = read(&file).and_then(|s| serde_json::from_str::<Value>(&s).ok()) else {
        return;
    };
    let Some(meta) = local(&file) else { return };
    if let Some(row) = add(
        rows,
        folder,
        "unreal",
        opened.unwrap_or_else(|| modified(&meta)),
    ) {
        row.engine_version = descriptor["EngineAssociation"].as_str().map(str::to_owned);
    }
}
