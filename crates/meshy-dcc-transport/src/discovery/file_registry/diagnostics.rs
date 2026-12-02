//! In-process rate limiting and counters for `services.lock` contention.
//!
//! Every DCC sidecar heartbeats into the same `services.json`. When several
//! contend, each write that waits past the slow threshold used to log its own
//! WARN, and a busy process filled its log with identical lines. Slow waits
//! are now grouped per registry directory: a contention episode runs until a
//! write acquires the lock without retrying. The first slow wait logs a WARN;
//! later ones are merged into a count (and logged at debug), and at most one
//! WARN per [`WARN_INTERVAL`] reports how many were merged, within one episode
//! or across episodes that follow each other closely.
//!
//! The limit applies per process: each sidecar or gateway process logs at
//! most one such WARN per interval. Everything stays in this process's
//! memory: nothing is written beside the registry, and reading the counters
//! opens no registry file or lock.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::LockWaitLevel;

/// Minimum time between two slow-wait WARNs for one registry directory.
pub(super) const WARN_INTERVAL: Duration = Duration::from_secs(60);

/// Lock-contention counters for one registry directory, in this process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RegistryLockDiagnostics {
    /// Write transactions that acquired the lock only after a slow wait.
    pub slow_lock_waits: u64,
    /// Slow waits counted into a later WARN instead of logging their own.
    pub merged_lock_warnings: u64,
    /// Contention episodes that included at least one slow wait.
    pub contention_episodes: u64,
    /// Write transactions that gave up waiting for the lock.
    pub lock_timeouts: u64,
    /// Most recent lock wait, in milliseconds.
    pub last_lock_wait_ms: u64,
    /// Longest lock wait, in milliseconds.
    pub max_lock_wait_ms: u64,
}

/// What a recorded lock wait should log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SlowWaitLog {
    /// Not a slow wait.
    Quiet,
    /// A slow wait counted into the next WARN instead of its own.
    Merged,
    /// One WARN. `merged` slow waits since the previous WARN were not logged;
    /// `episode_started` tells whether this wait opened a new episode.
    Warn { episode_started: bool, merged: u64 },
}

#[derive(Debug, Default)]
struct State {
    counters: RegistryLockDiagnostics,
    episode_open: bool,
    last_warn: Option<Instant>,
    merged_since_warn: u64,
}

/// Shared by every `FileRegistry` handle on one registry directory.
#[derive(Debug, Default)]
pub(super) struct LockContention {
    state: Mutex<State>,
}

impl LockContention {
    pub(super) fn record_wait(
        &self,
        elapsed: Duration,
        level: LockWaitLevel,
        now: Instant,
    ) -> SlowWaitLog {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let waited_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        state.counters.last_lock_wait_ms = waited_ms;
        state.counters.max_lock_wait_ms = state.counters.max_lock_wait_ms.max(waited_ms);
        match level {
            LockWaitLevel::Quiet => {
                state.episode_open = false;
                SlowWaitLog::Quiet
            }
            LockWaitLevel::Retry => SlowWaitLog::Quiet,
            LockWaitLevel::Slow => {
                state.counters.slow_lock_waits += 1;
                let episode_started = !state.episode_open;
                if episode_started {
                    state.episode_open = true;
                    state.counters.contention_episodes += 1;
                }
                let due = state
                    .last_warn
                    .is_none_or(|last| now.saturating_duration_since(last) >= WARN_INTERVAL);
                if due {
                    state.last_warn = Some(now);
                    SlowWaitLog::Warn {
                        episode_started,
                        merged: std::mem::take(&mut state.merged_since_warn),
                    }
                } else {
                    state.merged_since_warn += 1;
                    state.counters.merged_lock_warnings += 1;
                    SlowWaitLog::Merged
                }
            }
        }
    }

    pub(super) fn record_timeout(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.counters.lock_timeouts += 1;
    }

    pub(super) fn snapshot(&self) -> RegistryLockDiagnostics {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .counters
    }
}

static CONTENTION: LazyLock<Mutex<HashMap<PathBuf, Arc<LockContention>>>> =
    LazyLock::new(Mutex::default);

/// Handles may spell one directory differently (relative, through a
/// symlink); key by the resolved path so they share one limiter.
fn key(registry_dir: &Path) -> PathBuf {
    std::fs::canonicalize(registry_dir).unwrap_or_else(|_| registry_dir.to_path_buf())
}

/// The contention state every handle on `registry_dir` shares.
pub(super) fn for_registry(registry_dir: &Path) -> Arc<LockContention> {
    CONTENTION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key(registry_dir))
        .or_default()
        .clone()
}

/// Lock-contention counters this process has recorded for `registry_dir`;
/// all zero when it has not written there.
#[must_use]
pub fn registry_lock_diagnostics(registry_dir: &Path) -> RegistryLockDiagnostics {
    CONTENTION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key(registry_dir))
        .map(|contention| contention.snapshot())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::super::{FileRegistry, REGISTRY_LOCK_FILE};
    use super::*;
    use crate::discovery::types::ServiceEntry;
    use fs4::FileExt;

    const SLOW: Duration = Duration::from_millis(300);

    #[test]
    fn warn_repeats_after_the_interval_with_the_merged_count() {
        let contention = LockContention::default();
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let interval = WARN_INTERVAL.as_secs();

        assert_eq!(
            contention.record_wait(SLOW, LockWaitLevel::Slow, at(0)),
            SlowWaitLog::Warn {
                episode_started: true,
                merged: 0
            }
        );
        for secs in 1..=3 {
            assert_eq!(
                contention.record_wait(SLOW, LockWaitLevel::Slow, at(secs)),
                SlowWaitLog::Merged
            );
        }
        // A retry keeps the episode open.
        contention.record_wait(Duration::from_millis(20), LockWaitLevel::Retry, at(4));
        assert_eq!(
            contention.record_wait(SLOW, LockWaitLevel::Slow, at(interval)),
            SlowWaitLog::Warn {
                episode_started: false,
                merged: 3
            }
        );

        // A quick acquisition ends the episode; one that starts right after is
        // still rate limited and reported by the next WARN.
        contention.record_wait(Duration::ZERO, LockWaitLevel::Quiet, at(interval + 1));
        assert_eq!(
            contention.record_wait(SLOW, LockWaitLevel::Slow, at(interval + 2)),
            SlowWaitLog::Merged
        );
        assert_eq!(
            contention.record_wait(SLOW, LockWaitLevel::Slow, at(2 * interval)),
            SlowWaitLog::Warn {
                episode_started: false,
                merged: 1
            }
        );

        let counters = contention.snapshot();
        assert_eq!(counters.slow_lock_waits, 7);
        assert_eq!(counters.merged_lock_warnings, 4);
        assert_eq!(counters.contention_episodes, 2);
        assert_eq!(counters.max_lock_wait_ms, 300);
        assert_eq!(counters.last_lock_wait_ms, 300);
        assert_eq!(counters.lock_timeouts, 0);
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn lock_timeouts_are_counted_in_memory_only() {
        let dir = tempfile::tempdir().unwrap();
        let registry = FileRegistry::new_with_lock_policy(
            dir.path(),
            Duration::from_millis(20),
            Duration::from_millis(1),
        )
        .unwrap();
        let entry = ServiceEntry::new("maya", "127.0.0.1", 19110);
        registry.register(entry.clone()).unwrap();
        let before = entries(dir.path());
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.path().join(REGISTRY_LOCK_FILE))
            .unwrap();
        FileExt::lock(&holder).unwrap();

        assert!(registry.heartbeat(&entry.key()).is_err());

        let counters = registry_lock_diagnostics(dir.path());
        assert_eq!(counters.lock_timeouts, 1);
        assert_eq!(registry.lock_diagnostics(), counters);
        assert_eq!(entries(dir.path()), before, "no diagnostics file on disk");
        assert_eq!(registry_lock_diagnostics(&dir.path().join(".")), counters);
        let unrelated = tempfile::tempdir().unwrap();
        assert_eq!(
            registry_lock_diagnostics(unrelated.path()),
            RegistryLockDiagnostics::default()
        );
    }

    /// Handles that reach one directory through different paths share one
    /// limiter: the key is the resolved directory, not the spelling.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_spelling_shares_the_counters_and_the_limiter() {
        let dir = tempfile::tempdir().unwrap();
        let aliases = tempfile::tempdir().unwrap();
        let alias = aliases.path().join("registry");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        let direct = FileRegistry::new(dir.path()).unwrap();
        let through_alias = FileRegistry::new(&alias).unwrap();
        let now = Instant::now();

        assert!(matches!(
            direct
                .lock_contention
                .record_wait(SLOW, LockWaitLevel::Slow, now),
            SlowWaitLog::Warn { .. }
        ));
        assert_eq!(
            through_alias
                .lock_contention
                .record_wait(SLOW, LockWaitLevel::Slow, now),
            SlowWaitLog::Merged
        );

        let counters = registry_lock_diagnostics(&alias);
        assert_eq!(counters.slow_lock_waits, 2);
        assert_eq!(counters.merged_lock_warnings, 1);
        assert_eq!(counters, registry_lock_diagnostics(dir.path()));
        assert_eq!(counters, direct.lock_diagnostics());
    }
}
