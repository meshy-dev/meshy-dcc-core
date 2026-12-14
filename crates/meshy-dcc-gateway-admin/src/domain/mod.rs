//! Admin domain types with no dependency on gateway application state.

pub mod agent_context {
    pub use meshy_dcc_gateway_core::domain::agent_context::*;
}

pub mod trace {
    pub use crate::trace_log::TraceLog;
    pub use meshy_dcc_gateway_core::domain::trace::*;
}

pub use trace::*;

#[cfg(test)]
use axum::http::HeaderMap;
#[cfg(test)]
use std::time::SystemTime;
#[cfg(test)]
#[path = "../trace_tests.rs"]
mod trace_tests;
