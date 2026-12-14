//! Compatibility paths for domain types owned by `meshy-dcc-gateway-core`
//! (and `TraceLog` owned by `meshy-dcc-gateway-admin` when `admin` is enabled).

pub mod agent_context {
    pub use meshy_dcc_gateway_core::domain::agent_context::*;
}

pub mod trace {
    #[cfg(feature = "admin")]
    pub use meshy_dcc_gateway_admin::TraceLog;
    pub use meshy_dcc_gateway_core::domain::trace::*;
}

pub use trace::*;
