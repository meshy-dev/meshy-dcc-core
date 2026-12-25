//! Process identity and lineage envelope for registry rows.
//!
//! A [`ServiceEntry`](super::types::ServiceEntry) identifies a service by
//! `(dcc_type, instance_id)` and carries the owner `pid`, but nothing explains
//! where a row came from: whether two rows belong to the same launch, whether a
//! row is the real DCC host or a wrapper around it, and when the process
//! started as opposed to when it registered.
//!
//! The types here are the additive envelope that answers those questions. Every
//! part is optional and skipped when unset, so rows written by adapters that
//! predate the envelope keep their exact current wire shape, and readers built
//! before the envelope keep working unchanged.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

/// Role of the process that owns a registry row.
///
/// Serialised as a plain string (`"host"` / `"launcher"` / `"sidecar"`). The
/// three known roles match case-insensitively; any other value deserialises
/// into [`ServiceRole::Custom`] and round-trips verbatim — only surrounding
/// whitespace is trimmed. A newer producer publishing `"Gateway-Sidecar"`
/// therefore never makes an older reader fail or silently rewrite the row.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ServiceRole {
    /// The DCC application process itself (embedded adapter / plugin).
    Host,
    /// A wrapper that starts other processes and may exit before them.
    Launcher,
    /// A helper process that watches a DCC host on its behalf.
    Sidecar,
    /// Any other role; preserved verbatim for forward compatibility.
    Custom(String),
}

impl ServiceRole {
    /// Wire value of this role.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Host => "host",
            Self::Launcher => "launcher",
            Self::Sidecar => "sidecar",
            Self::Custom(value) => value.as_str(),
        }
    }
}

/// Map a raw role string onto a variant.
///
/// Known roles are matched on the trimmed, lowercased value so producers can
/// spell them however they like. Everything else keeps its original spelling,
/// which is what makes a producer-defined role survive a registry round-trip
/// unchanged.
fn from_raw(raw: &str) -> ServiceRole {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "host" => ServiceRole::Host,
        "launcher" => ServiceRole::Launcher,
        "sidecar" => ServiceRole::Sidecar,
        _ => ServiceRole::Custom(trimmed.to_string()),
    }
}

impl From<&str> for ServiceRole {
    fn from(raw: &str) -> Self {
        from_raw(raw)
    }
}

impl From<String> for ServiceRole {
    fn from(raw: String) -> Self {
        from_raw(&raw)
    }
}

impl FromStr for ServiceRole {
    type Err = std::convert::Infallible;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Ok(Self::from(raw))
    }
}

impl fmt::Display for ServiceRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ServiceRole {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ServiceRole {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from(raw))
    }
}

/// Seconds since the Unix epoch, for JSON projections that must stay
/// platform-neutral (the std `SystemTime` serde shape is Rust-specific).
#[must_use]
pub fn system_time_to_unix_secs(time: SystemTime) -> Option<u64> {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_secs())
}

/// When the running process `pid` started, at one-second resolution.
///
/// `None` when no such process is running, including a zombie that has exited
/// but was not reaped yet, and when its start time cannot be read: on macOS a
/// process owned by another user reports a start time of 0. Comparing the
/// result with the time a pid was recorded tells the recorded process apart
/// from a later one that reuses its id, so a caller must treat `None` as "not
/// the recorded process".
#[must_use]
pub fn running_process_started_at(pid: u32) -> Option<SystemTime> {
    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    let process = system.process(pid)?;
    known_start_time(process.status(), process.start_time())
}

/// What the OS reports about one running process, for a caller that has to
/// prove it is a process it started itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningProcess {
    /// `None` when the start time cannot be read.
    pub started_at: Option<SystemTime>,
    /// `None` when the executable cannot be read.
    pub executable: Option<PathBuf>,
    pub variable: ProcessVariable,
}

/// One variable of another process's initial environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessVariable {
    /// The OS does not let this user read the environment, or it is empty.
    Unreadable,
    /// The environment was read and does not hold the variable.
    Missing,
    Value(String),
}

/// Observe the running process `pid` and the variable `name` it was started
/// with. `None` when no such process is running, including a zombie.
///
/// Only the named variable leaves this function: the rest of the environment
/// may hold secrets.
#[must_use]
pub fn observe_running_process(pid: u32, name: &str) -> Option<RunningProcess> {
    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing()
            .with_exe(UpdateKind::Always)
            .with_environ(UpdateKind::Always),
    );
    let process = system.process(pid)?;
    if process.status() == ProcessStatus::Zombie {
        return None;
    }
    Some(RunningProcess {
        started_at: known_start_time(process.status(), process.start_time()),
        executable: process.exe().map(PathBuf::from),
        variable: process_variable(process.environ(), name),
    })
}

fn process_variable(environment: &[OsString], name: &str) -> ProcessVariable {
    if environment.is_empty() {
        return ProcessVariable::Unreadable;
    }
    environment
        .iter()
        .filter_map(|variable| variable.to_str()?.split_once('='))
        .find(|(key, _)| *key == name)
        .map_or(ProcessVariable::Missing, |(_, value)| {
            ProcessVariable::Value(value.to_string())
        })
}

/// A start time that identifies a running process, or `None` for an exited
/// (zombie) process and for an unreadable start time, which reads as 0.
fn known_start_time(status: ProcessStatus, start_time_secs: u64) -> Option<SystemTime> {
    if status == ProcessStatus::Zombie || start_time_secs == 0 {
        return None;
    }
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(start_time_secs))
}

#[cfg(test)]
#[path = "service_identity_tests.rs"]
mod tests;
