//! Local admin UI only. A selection is a suggestion for the existing installer.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use meshy_dcc_lifecycle::application::install::{InstallService, receipt};
use meshy_dcc_lifecycle::domain::install::meshy_dcc_data_dir;
use serde::{Deserialize, Serialize};

#[cfg(target_os = "macos")]
#[path = "path_picker/macos.rs"]
mod native;
#[cfg(windows)]
#[path = "path_picker/windows.rs"]
mod native;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Folder,
    App,
}

pub enum Outcome {
    Picked(PathBuf),
    Cancelled,
    Busy,
    Unavailable,
    InvalidConnector,
}

static PICKER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn pick(dcc_type: String, mode: Mode, initial_dir: Option<PathBuf>) -> Outcome {
    single_flight(choose(dcc_type, mode, initial_dir)).await
}

async fn single_flight(work: impl Future<Output = Outcome>) -> Outcome {
    let Ok(_guard) = PICKER.try_lock() else {
        return Outcome::Busy;
    };
    work.await
}

async fn choose(dcc_type: String, mode: Mode, initial_dir: Option<PathBuf>) -> Outcome {
    let prepared = tokio::task::spawn_blocking(move || {
        if !InstallService::bundled()
            .catalog_entries(None)
            .is_ok_and(|entries| entries.iter().any(|entry| entry.dcc.contains(&dcc_type)))
        {
            return None;
        }
        let file = meshy_dcc_data_dir().join("ui-prefs.json");
        let prefs = Preferences::read(&file);
        let initial = initial_dir
            .filter(|p| usable(p))
            .or_else(|| prefs.directory(&dcc_type, mode))
            .or_else(|| default_directory(&dcc_type, mode));
        Some((dcc_type, file, prefs, initial))
    })
    .await;
    let (dcc_type, file, mut prefs, initial) = match prepared {
        Ok(Some(prepared)) => prepared,
        Ok(None) => return Outcome::InvalidConnector,
        Err(_) => return Outcome::Unavailable,
    };

    #[cfg(any(windows, target_os = "macos"))]
    let result = native::show(mode, initial).await;
    #[cfg(not(any(windows, target_os = "macos")))]
    let result = {
        let _ = initial;
        Outcome::Unavailable
    };

    if let Outcome::Picked(path) = &result {
        prefs.remember(&dcc_type, mode, path);
        // A read-only or full disk must not discard the user's selection.
        let _ = tokio::task::spawn_blocking(move || prefs.save(&file)).await;
    }
    result
}

fn usable(path: &Path) -> bool {
    // Never probe a network share supplied as a hint.
    #[cfg(windows)]
    if !matches!(path.components().next(), Some(std::path::Component::Prefix(p))
        if matches!(p.kind(), std::path::Prefix::Disk(_)))
    {
        return false;
    }
    path.is_absolute() && path.is_dir()
}

fn default_directory(dcc_type: &str, mode: Mode) -> Option<PathBuf> {
    if matches!(mode, Mode::App) {
        return if cfg!(windows) {
            std::env::var_os("ProgramFiles").map(PathBuf::from)
        } else {
            Some(PathBuf::from("/Applications"))
        };
    }
    receipt::list()
        .into_iter()
        .rev()
        .filter(|r| r.dcc_type == dcc_type)
        .filter_map(|r| Some(r.project?.parent()?.to_owned()))
        .find(|dir| usable(dir))
        .or_else(dirs::document_dir)
}

#[derive(Default, Deserialize, Serialize)]
struct Preferences {
    last_picked_dirs: BTreeMap<String, PathBuf>,
}

impl Preferences {
    fn read(file: &Path) -> Self {
        fs::symlink_metadata(file)
            .ok()
            .filter(|m| m.is_file() && m.len() <= 1024 * 1024)
            .and_then(|_| fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save(&self, file: &Path) -> std::io::Result<()> {
        let dir = file.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut temp, self)?;
        temp.persist(file)?;
        Ok(())
    }

    fn key(host: &str, mode: Mode) -> String {
        let kind = match mode {
            Mode::Folder => "project",
            Mode::App => "app",
        };
        format!("{host}:{kind}")
    }

    fn directory(&self, host: &str, mode: Mode) -> Option<PathBuf> {
        self.last_picked_dirs
            .get(&Self::key(host, mode))
            .filter(|p| usable(p))
            .cloned()
    }

    fn remember(&mut self, host: &str, mode: Mode, picked: &Path) {
        let directory = match mode {
            Mode::Folder => Some(picked),
            Mode::App => picked.parent(),
        };
        if let Some(dir) = directory {
            self.last_picked_dirs
                .insert(Self::key(host, mode), dir.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_a_folder_and_the_apps_parent_separately() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ui-prefs.json");
        let project = dir.path().join("Island 游戏");
        fs::create_dir(&project).unwrap();
        let mut prefs = Preferences::read(&file);
        prefs.remember("godot", Mode::Folder, &project);
        prefs.remember("godot", Mode::App, &dir.path().join("Godot.exe"));
        prefs.save(&file).unwrap();
        let prefs = Preferences::read(&file);
        assert_eq!(prefs.directory("godot", Mode::App), Some(dir.path().into()));
        assert_eq!(
            prefs.directory("godot", Mode::Folder),
            Some(project.clone())
        );
        assert!(prefs.directory("unity", Mode::Folder).is_none());
        fs::remove_dir(&project).unwrap();
        assert!(prefs.directory("godot", Mode::Folder).is_none());
        fs::write(&file, b"{").unwrap();
        assert!(
            Preferences::read(&file)
                .directory("godot", Mode::App)
                .is_none()
        );
    }

    #[tokio::test]
    async fn only_one_picker_until_request_is_dropped() {
        tokio::select! {
            biased;
            _ = single_flight(std::future::pending()) => unreachable!(),
            outcome = pick("unity".to_owned(), Mode::Folder, None) => {
                assert!(matches!(outcome, Outcome::Busy));
            }
        }
        assert!(matches!(
            single_flight(async { Outcome::Cancelled }).await,
            Outcome::Cancelled
        ));
    }
}

#[cfg(all(test, windows))]
mod windows_tests;
