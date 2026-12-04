//! Status and diagnostic commands leave a staged update for the next command
//! that acts, and so do the helper processes they start: the version probe,
//! the background update check and an auto-started gateway.
//!
//! Applying a staged update replaces a binary and restarts it. A helper that
//! applied one on behalf of `meshy-dcc list` would update the installation
//! behind a read, or update the gateway without the CLI.
//!
//! The request covers one hop. Only a command that is itself read-only passes
//! it on (see [`leave_in_place`]). Every `meshy-dcc` and `meshy-dcc-server`
//! process takes it out of its environment first thing in `main` (see
//! [`take_from_environment`]), so nothing a helper starts inherits it: not the
//! DCC hosts an auto-started gateway launches, not a gateway those hosts
//! rebuild, and not the successor of `gateway --daemon` or `--restart`. And
//! only the helper shapes honour it, never a command that acts.

use std::sync::atomic::{AtomicBool, Ordering};

/// Set on a helper process by a status or diagnostic command: the helper
/// leaves any staged update in place.
pub const LEAVE_STAGED_UPDATE_ENV: &str = "MESHY_DCC_LEAVE_STAGED_UPDATE";

static REQUESTED: AtomicBool = AtomicBool::new(false);
static LEAVING: AtomicBool = AtomicBool::new(false);

/// Remember whether this process was asked to leave a staged update in place,
/// and remove the request from the environment so no process this one starts
/// inherits it.
///
/// # Safety
///
/// Call it at the start of `main`, before any other thread exists: removing
/// an environment variable while another thread reads or writes the
/// environment is undefined behaviour.
pub unsafe fn take_from_environment() {
    let requested = std::env::var(LEAVE_STAGED_UPDATE_ENV).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    REQUESTED.store(requested, Ordering::Relaxed);
    // SAFETY: the caller guarantees no other thread exists yet.
    unsafe { std::env::remove_var(LEAVE_STAGED_UPDATE_ENV) };
}

/// Whether the process that started this one asked it to leave a staged
/// update in place, as read by [`take_from_environment`]. Only a helper
/// invocation may act on it.
#[must_use]
pub fn requested_by_parent() -> bool {
    REQUESTED.load(Ordering::Relaxed)
}

/// Record that this process runs a status or diagnostic command, so the
/// helpers it starts leave staged updates in place too.
pub fn leave_in_place() {
    LEAVING.store(true, Ordering::Relaxed);
}

/// Whether this process runs a status or diagnostic command.
#[must_use]
pub fn leaving() -> bool {
    LEAVING.load(Ordering::Relaxed)
}

/// The environment for a helper this process starts: the variable when this
/// process runs a status or diagnostic command, else nothing.
#[must_use]
pub fn helper_env() -> Option<(&'static str, &'static str)> {
    leaving().then_some((LEAVE_STAGED_UPDATE_ENV, "1"))
}
