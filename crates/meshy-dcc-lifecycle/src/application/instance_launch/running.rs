//! Whether an installed host is already open without its connector.
//!
//! A connector that loads with its host is picked up only when the host
//! starts, so one that was open before the install has to be restarted;
//! starting another copy would put an import into an empty window. The host
//! is the one the launch plan names, run by this user with a window. Whatever
//! cannot be told counts as not running: a start is never held up by a guess.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};
use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant;

use crate::domain::start_instance::LaunchPlan;

/// How long a host that was opened after its connector was installed may
/// take to connect before it counts as open without it.
pub const HOST_LOADING_TIME: Duration = Duration::from_secs(60);
/// How long [`HostProcesses::recent`] reuses a listing.
const RECENT: Duration = Duration::from_secs(2);
/// The longest [`HostProcesses::recent`] takes.
const RECENT_LIMIT: Duration = Duration::from_millis(300);
/// The longest [`HostProcesses::current`] takes: it decides whether a second
/// copy is started, so it may take longer than a status answer.
const CURRENT_LIMIT: Duration = Duration::from_secs(2);

/// Programs of one installation that are the same host with a window, by
/// executable name without `.exe`. Any other host runs as the very file its
/// launch plan names.
const SAME_HOST: &[&[&str]] = &[
    // Houdini has one program per edition; its shortcuts and macOS apps start
    // those, not `houdini`.
    &[
        "houdini",
        "houdinifx",
        "houdinicore",
        "hindie",
        "happrentice",
    ],
    // On Windows, Blender's shortcuts run a launcher that starts `blender`.
    &["blender", "blender-launcher"],
];

/// Arguments that run a host without a window: Blender's and Maya's
/// background modes, and the unattended renders of 3ds Max.
const BACKGROUND_ARGS: &[&str] = &[
    "-b",
    "--background",
    "-c",
    "--command",
    "-batch",
    "-prompt",
    "-silent",
    "-mip",
];

/// Whether an installed host without an instance is open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HostRunState {
    /// Not open, or nothing certain is known.
    #[default]
    NotRunning,
    /// Opened moments ago; its connector may still connect.
    Starting,
    /// Open without its connector, which loads when the host is restarted.
    RestartRequired,
}

/// A process of this user.
#[derive(Debug, Clone)]
pub struct HostProcess {
    pub pid: u32,
    pub executable: PathBuf,
    /// The whole command line; empty when it cannot be read.
    pub command: Vec<String>,
    pub started_at: SystemTime,
}

type Listing = Option<Arc<Vec<HostProcess>>>;
type Lister = Arc<dyn Fn() -> Option<Vec<HostProcess>> + Send + Sync>;

/// The processes of this user, listed in the background and within a limit.
#[derive(Clone)]
pub struct HostProcesses {
    lister: Lister,
    /// One listing at a time: one that hangs is waited for, not repeated.
    listing: Arc<Semaphore>,
    recent: Arc<Mutex<Option<(Instant, Listing)>>>,
}

impl HostProcesses {
    /// The processes of this computer; every caller shares the listings.
    #[must_use]
    pub fn system() -> Self {
        static SYSTEM: OnceLock<HostProcesses> = OnceLock::new();
        SYSTEM
            .get_or_init(|| Self::listed_by(list_processes))
            .clone()
    }

    /// The processes `lister` lists, `None` when it cannot.
    #[must_use]
    pub fn listed_by(
        lister: impl Fn() -> Option<Vec<HostProcess>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            lister: Arc::new(lister),
            listing: Arc::new(Semaphore::new(1)),
            recent: Arc::default(),
        }
    }

    /// The processes as of at most two seconds ago, within 300 ms.
    async fn recent(&self) -> Listing {
        let deadline = Instant::now() + RECENT_LIMIT;
        let mut recent = tokio::time::timeout_at(deadline, self.recent.lock())
            .await
            .ok()?;
        if let Some((listed_at, listing)) = &*recent
            && listed_at.elapsed() < RECENT
        {
            return listing.clone();
        }
        let listing = self.list_by(deadline).await;
        *recent = Some((Instant::now(), listing.clone()));
        listing
    }

    /// The processes now.
    pub(super) async fn current(&self) -> Listing {
        self.list_by(Instant::now() + CURRENT_LIMIT).await
    }

    async fn list_by(&self, deadline: Instant) -> Listing {
        let listing = async {
            let permit = self.listing.clone().acquire_owned().await.ok()?;
            let lister = self.lister.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                lister()
            })
            .await
            .ok()?
        };
        let listing = tokio::time::timeout_at(deadline, listing).await;
        if !matches!(listing, Ok(Some(_))) {
            tracing::debug!("the running processes could not be listed in time");
        }
        listing.ok().flatten().map(Arc::new)
    }
}

/// Every process of this user whose executable and start time can be read.
fn list_processes() -> Option<Vec<HostProcess>> {
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_exe(UpdateKind::Always)
            .with_cmd(UpdateKind::Always)
            .with_user(UpdateKind::Always),
    );
    let user = system
        .process(sysinfo::get_current_pid().ok()?)?
        .user_id()?;
    Some(
        system
            .processes()
            .values()
            .filter(|process| {
                process.user_id() == Some(user)
                    && process.status() != ProcessStatus::Zombie
                    && process.start_time() != 0
            })
            .filter_map(|process| {
                Some(HostProcess {
                    pid: process.pid().as_u32(),
                    executable: process.exe()?.to_path_buf(),
                    command: process
                        .cmd()
                        .iter()
                        .map(|arg| arg.to_string_lossy().into_owned())
                        .collect(),
                    started_at: SystemTime::UNIX_EPOCH
                        .checked_add(Duration::from_secs(process.start_time()))?,
                })
            })
            .collect(),
    )
}

/// Whether the host of the registry's launch plan for `dcc_type` is open, as
/// of at most two seconds ago. `installed_at` is when its connector was
/// installed. Processes are listed only for a plan they can matter to.
pub async fn host_run_state(
    registry_dir: &Path,
    dcc_type: &str,
    installed_at: Option<SystemTime>,
    processes: &HostProcesses,
) -> HostRunState {
    let Ok(plan) = super::host_start::host_plan(registry_dir, dcc_type) else {
        return HostRunState::NotRunning;
    };
    if !connects_when_opened_by_hand(&plan) {
        return HostRunState::NotRunning;
    }
    let Some(running) = processes.recent().await else {
        return HostRunState::NotRunning;
    };
    run_state(
        &open_hosts(&plan, &running),
        installed_at,
        SystemTime::now(),
    )
}

/// Whether the host of `plan` also connects when the user opens it. A plan
/// that passes arguments needs them to connect (a script the host runs, or a
/// connector program that attaches to the host), so restarting the host by
/// hand would not help, and an open one does not keep the plan from running.
pub(super) fn connects_when_opened_by_hand(plan: &LaunchPlan) -> bool {
    plan.argv.len() == 1
}

/// The processes that are the host of `plan` with a window.
pub(super) fn open_hosts<'a>(
    plan: &LaunchPlan,
    processes: &'a [HostProcess],
) -> Vec<&'a HostProcess> {
    let host = resolved(&plan.executable);
    let names = [program_name(&plan.executable), program_name(&host)];
    let same_host: Vec<&str> = SAME_HOST
        .iter()
        .filter(|programs| programs.contains(&names[1].as_str()))
        .flat_map(|programs| programs.iter().copied())
        .collect();
    processes
        .iter()
        .filter(|process| {
            // Only a process that may be the host is looked up on disk.
            let name = program_name(&process.executable);
            let edition = same_host.contains(&name.as_str());
            if !(edition || names.contains(&name))
                || !process.executable.is_absolute()
                || !has_window(&process.command)
            {
                return false;
            }
            let executable = resolved(&process.executable);
            same_path(&executable, &host)
                || edition && same_path(&installation(&executable), &installation(&host))
        })
        .collect()
}

/// What `open`, the open copies of a host without an instance, mean.
pub(super) fn run_state(
    open: &[&HostProcess],
    installed_at: Option<SystemTime>,
    now: SystemTime,
) -> HostRunState {
    let loading = |process: &&HostProcess| {
        installed_at.is_none_or(|installed_at| process.started_at >= installed_at)
            && now
                .duration_since(process.started_at)
                .map_or(true, |age| age < HOST_LOADING_TIME)
    };
    if open.is_empty() {
        HostRunState::NotRunning
    } else if open.iter().any(loading) {
        HostRunState::Starting
    } else {
        HostRunState::RestartRequired
    }
}

/// Whether `command` runs a host with a window. One that cannot be read may
/// be a background render, so it does not count.
fn has_window(command: &[String]) -> bool {
    !command.is_empty()
        && !command
            .iter()
            .skip(1)
            // What follows is for a script, not for the host.
            .take_while(|arg| *arg != "--")
            .any(|arg| BACKGROUND_ARGS.contains(&arg.to_ascii_lowercase().as_str()))
}

/// `path` without symlinks, Windows short names or other spellings.
fn resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether two resolved paths are the same, as the file systems of macOS and
/// Windows compare them.
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || cfg!(any(target_os = "macos", windows))
            && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

fn program_name(executable: &Path) -> String {
    let name = executable
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_string()
}

/// The folder of the installation `executable` belongs to: on macOS the
/// folder that holds the installation's `Frameworks` and its apps, or a
/// single app; elsewhere the folder it is in.
fn installation(executable: &Path) -> PathBuf {
    for path in executable.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let (Some(name), Some(parent)) = (path.file_name(), path.parent()) else {
            continue;
        };
        if name == "Frameworks" {
            return parent.to_path_buf();
        }
        if Path::new(name)
            .extension()
            .is_some_and(|extension| extension == "app")
        {
            let suite = parent.join("Frameworks").is_dir();
            return if suite { parent } else { path }.to_path_buf();
        }
    }
    executable.parent().unwrap_or(executable).to_path_buf()
}

#[cfg(test)]
#[path = "running_tests.rs"]
mod tests;
