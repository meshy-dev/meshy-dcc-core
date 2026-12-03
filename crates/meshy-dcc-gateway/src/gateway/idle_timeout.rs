//! Gateway idle-timeout defaults and shutdown timing, in one place.
//!
//! `--gateway-idle-timeout-secs` / `MESHY_DCC_GATEWAY_IDLE_TIMEOUT_SECS` has
//! a different default per entry point. The values are deliberately not
//! interchangeable; the test below pins each one.
//!
//! - [`SERVER_DEFAULT`] (30 s): a gateway run directly (`GatewayConfig`,
//!   `meshy-dcc-server gateway`, the embedded auto-gateway).
//! - [`AUTO_ENSURE_DEFAULT`] (300 s): the machine-wide gateway a host
//!   process starts on its own behalf (sidecar, server, Python guardian).
//! - [`MIN_AUTOLAUNCH`] (30 s): the floor the sidecar applies to an
//!   auto-launch override.
//! - [`CLI_DAEMON_START_DEFAULT`] (0): `meshy-dcc gateway start`; an
//!   operator-managed gateway never idles out.
//! - [`CLI_AUTO_ENSURE_DEFAULT`] (30 s): the gateway the CLI starts for a
//!   command.
//! - [`FIRST_BACKEND_GRACE`] (10 min): the wait for a gateway's first host.

use std::time::Duration;

/// Idle timeout for a gateway that is run directly.
pub const SERVER_DEFAULT: u64 = 30;

/// Idle timeout for the machine-wide gateway a host process starts.
pub const AUTO_ENSURE_DEFAULT: u64 = 300;

/// Smallest idle timeout the sidecar lets an auto-launch override set (0
/// still persists).
pub const MIN_AUTOLAUNCH: u64 = 30;

/// Idle timeout for `meshy-dcc gateway start`: off.
pub const CLI_DAEMON_START_DEFAULT: u64 = 0;

/// Idle timeout for the gateway the CLI starts on demand.
pub const CLI_AUTO_ENSURE_DEFAULT: u64 = 30;

/// How long a gateway waits for its first host. `start-instance` starts the
/// gateway before the host, and a host can take minutes to open a project; a
/// gateway that leaves first makes that host serve as the gateway itself.
pub const FIRST_BACKEND_GRACE: Duration = Duration::from_secs(600);

/// How often the idle timer samples the live hosts.
pub const IDLE_POLL: Duration = Duration::from_secs(5);

/// How long a stopping gateway lets in-flight requests finish before it
/// closes the connections still open.
///
/// The listeners stop accepting at once; this only bounds the wait for
/// requests already accepted, and a call that needs longer is still cut off.
/// A `GET /mcp` event stream never finishes on its own, so a connected client
/// holds shutdown for the whole window. It equals the handoff grace announced
/// to clients, and stays below the 10 s that `meshy-dcc gateway stop` and
/// `gateway restart` wait for the old gateway. Those drain on Unix, where they
/// send the daemon a termination signal; on Windows they end the process.
pub const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// How long a stopping gateway waits for the connections it closed after the
/// drain window to release their sockets.
pub const CONNECTION_RELEASE: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_point_defaults_keep_their_values() {
        assert_eq!(SERVER_DEFAULT, 30);
        assert_eq!(AUTO_ENSURE_DEFAULT, 300);
        assert_eq!(MIN_AUTOLAUNCH, 30);
        assert_eq!(CLI_DAEMON_START_DEFAULT, 0);
        assert_eq!(CLI_AUTO_ENSURE_DEFAULT, 30);
        assert_eq!(FIRST_BACKEND_GRACE, Duration::from_secs(600));
        assert_eq!(IDLE_POLL, Duration::from_secs(5));
    }

    #[test]
    fn drain_window_is_bounded_and_short() {
        assert!(DRAIN_GRACE > Duration::ZERO);
        assert!(DRAIN_GRACE + CONNECTION_RELEASE < Duration::from_secs(10));
    }
}
