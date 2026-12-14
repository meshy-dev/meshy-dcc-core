//! Shared product operations used by both the `meshy-dcc` CLI and the
//! gateway's admin UI endpoints.
//!
//! Keeping these services in one crate below both `meshy-dcc` and
//! `meshy-dcc-gateway` guarantees one implementation and one JSON contract
//! without spawning `meshy-dcc` subprocesses from the gateway.

pub mod agent_skill;
pub mod connectors;
pub mod current_exe;
pub mod redaction;
pub mod report;
pub mod update;
