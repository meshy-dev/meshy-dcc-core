//! Apps that would close together with the background service on macOS.
//!
//! launchd ends the process group of a service with it. Releases up to 0.4.2
//! left the apps they opened in that group, so whatever ends the service asks
//! here first. The group decides, not the registry: an app whose connector
//! never answered would close all the same.

use serde::{Deserialize, Serialize};

/// Stable code for [`AppsOpen`] in machine-readable output.
pub const APPS_OPEN: &str = "apps_open";

/// [`AppsOpen::retry`] for a command.
pub const RETRY_COMMAND: &str = "run the command again";

/// A process that is not Meshy DCC's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenApp {
    pub name: String,
    pub pid: u32,
}

/// Why the background service was not stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppsOpen {
    pub apps: Vec<OpenApp>,
    /// How to repeat what was refused.
    pub retry: &'static str,
}

impl std::error::Error for AppsOpen {}

/// One line: the macOS app shows only the first line of an error.
impl std::fmt::Display for AppsOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let apps: Vec<String> = self
            .apps
            .iter()
            .map(|app| format!("{} (PID {})", app.name, app.pid))
            .collect();
        let (verb, them) = match apps.len() {
            1 => ("is", "it"),
            _ => ("are", "them"),
        };
        write!(
            f,
            "{} {verb} open and would close together with the Meshy DCC background service, \
             so it was not stopped. Save your work and quit {them} (in Activity Monitor if there \
             is no window), then {}.",
            apps.join(", "),
            self.retry
        )
    }
}

/// Refuse to end the background service while apps would close with it.
///
/// `stopping` is the gateway about to be stopped; one that launchd does not run
/// takes nothing with it. `None` stands for the service itself.
///
/// # Errors
///
/// [`AppsOpen`], or that the processes could not be listed.
#[cfg(target_os = "macos")]
pub fn check(stopping: Option<u32>) -> anyhow::Result<()> {
    use anyhow::Context as _;

    let Some(service) = crate::registered_service::service_process() else {
        return Ok(());
    };
    if stopping.is_some_and(|pid| pid != service) {
        return Ok(());
    }
    let output = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,pgid=,stat=,comm="])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .context("Could not check which apps would close with the background service")?;
    let apps = apps_in_group(&String::from_utf8_lossy(&output.stdout), service);
    if apps.is_empty() {
        return Ok(());
    }
    Err(AppsOpen {
        apps,
        retry: RETRY_COMMAND,
    }
    .into())
}

/// systemd keeps the apps (`KillMode=process`), and Windows ends the gateway
/// alone.
#[cfg(not(target_os = "macos"))]
pub fn check(_stopping: Option<u32>) -> anyhow::Result<()> {
    Ok(())
}

/// The apps in the process group `group` of a `ps` listing with the columns
/// pid, ppid, pgid, stat and comm. An app's own helpers go with it, so they are
/// listed only once it is gone. `scripts/install-cli.sh` does the same.
#[cfg(any(target_os = "macos", test))]
fn apps_in_group(listing: &str, group: u32) -> Vec<OpenApp> {
    let processes: Vec<(OpenApp, u32)> = listing
        .lines()
        .filter_map(|line| {
            let mut rest = line;
            let mut column = || {
                let (value, after) = rest.trim_start().split_once(char::is_whitespace)?;
                rest = after;
                Some(value)
            };
            let pid = column()?.parse().ok()?;
            let parent = column()?.parse().ok()?;
            let pgid: u32 = column()?.parse().ok()?;
            // An app that has quit stays a zombie until the gateway ends.
            let ended = column()?.starts_with('Z');
            let program = rest.trim();
            (pgid == group && !ended && !is_own_program(program)).then(|| {
                let name = app_name(program).to_string();
                (OpenApp { name, pid }, parent)
            })
        })
        .collect();
    let mut apps: Vec<OpenApp> = processes
        .iter()
        .filter(|(app, parent)| {
            !processes
                .iter()
                .any(|(other, _)| other.pid == *parent && other.name == app.name)
        })
        .map(|(app, _)| app.clone())
        .collect();
    apps.sort_by_key(|app| app.pid);
    apps
}

#[cfg(any(target_os = "macos", test))]
fn file_name(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// The gateway, a connector's sidecar and the desktop automation companion.
#[cfg(any(target_os = "macos", test))]
fn is_own_program(program: &str) -> bool {
    let name = file_name(program);
    name == "meshy-dcc" || name.starts_with("meshy-dcc-") || name == "dcc-cua"
}

/// `Blender` for `/Applications/Blender.app/Contents/MacOS/Blender`, and for
/// anything inside that app; else the program's file name.
#[cfg(any(target_os = "macos", test))]
fn app_name(program: &str) -> &str {
    program
        .split('/')
        .find_map(|part| part.strip_suffix(".app"))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| file_name(program))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, pid: u32) -> OpenApp {
        OpenApp {
            name: name.into(),
            pid,
        }
    }

    /// `tests/test_cli_install_scripts.py` gives the installer the same listing.
    #[test]
    fn every_live_process_of_the_group_counts_except_our_own() {
        let listing = include_str!("../../../tests/fixtures/macos-service-group.txt");
        assert_eq!(
            apps_in_group(listing, 603),
            [
                app("Blender", 819),
                app("Autodesk Maya 2026", 900),
                app("some tool", 950),
                app("Unity", 970),
            ]
        );
        assert_eq!(apps_in_group(listing, 700), [app("Godot", 701)]);
        assert!(apps_in_group(listing, 999).is_empty());
    }

    #[test]
    fn only_our_own_programs_left_means_nothing_to_wait_for() {
        let listing = "\
  603     1   603 S    /Users/a b/.local/bin/meshy-dcc
  604   603   603 Z    (Blender)
  605     1   603 S    /Users/a b/Library/meshy_dcc_core/bin/meshy-dcc-server
  606     1   603 S    dcc-cua
";
        assert_eq!(apps_in_group(listing, 603), []);
    }

    #[test]
    fn the_message_names_the_apps_and_the_next_steps_in_one_line() {
        let mut open = AppsOpen {
            apps: vec![app("Blender", 819)],
            retry: RETRY_COMMAND,
        };
        assert_eq!(
            open.to_string(),
            "Blender (PID 819) is open and would close together with the Meshy DCC background \
             service, so it was not stopped. Save your work and quit it (in Activity Monitor if \
             there is no window), then run the command again."
        );
        open.apps.push(app("Maya", 900));
        let both = open.to_string();
        assert!(both.starts_with("Blender (PID 819), Maya (PID 900) are open"));
        assert!(both.contains("quit them") && !both.contains('\n'));
    }
}
