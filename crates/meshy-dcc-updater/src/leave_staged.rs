//! Status and diagnostic commands leave a staged update for the next command
//! that acts, and so do the helper processes they start: the version probe,
//! the background update check and an auto-started gateway.
//!
//! Applying a staged update replaces a binary and restarts it. A helper that
//! applied one on behalf of `meshy-dcc list` would update the installation
//! behind a read, or update the gateway without the CLI.
//!
//! The request covers one hop. Only a command that is itself read-only passes
//! it on (see [`leave_in_place`]); only those three helper shapes honour it,
//! never a command that acts; and the gateway launcher strips an inherited
//! copy. So the CLI commands a gateway runs for its own update button, or
//! anything a DCC host it launched runs, still apply updates.

use std::sync::atomic::{AtomicBool, Ordering};

/// Set on a helper process by a status or diagnostic command: the helper
/// leaves any staged update in place.
pub const LEAVE_STAGED_UPDATE_ENV: &str = "MESHY_DCC_LEAVE_STAGED_UPDATE";

static LEAVING: AtomicBool = AtomicBool::new(false);

/// Whether the process that started this one asked it to leave a staged
/// update in place. Only a helper invocation may act on it.
#[must_use]
pub fn requested_by_parent() -> bool {
    std::env::var(LEAVE_STAGED_UPDATE_ENV).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Record that this process runs a status or diagnostic command, so the
/// helpers it starts leave staged updates in place too.
pub fn leave_in_place() {
    LEAVING.store(true, Ordering::Relaxed);
}

/// The environment for a helper this process starts: the variable when this
/// process runs a status or diagnostic command, else nothing.
#[must_use]
pub fn helper_env() -> Option<(&'static str, &'static str)> {
    LEAVING
        .load(Ordering::Relaxed)
        .then_some((LEAVE_STAGED_UPDATE_ENV, "1"))
}
