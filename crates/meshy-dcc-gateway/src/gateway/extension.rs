//! Optional route groups served only on the gateway's loopback listener.
//!
//! An extension crate implements [`LoopbackExtension`]; the binary registers it
//! once at startup with [`register_loopback_extension`]. When a gateway starts,
//! each registered extension builds its router from an [`ExtensionContext`] and
//! the gateway nests it at the extension's prefix on the loopback listener
//! only: the LAN listener never serves it. Extension routes sit outside the
//! gateway-wide origin guard and CORS layer and apply their own.
//!
//! The context is the whole surface an extension sees: gateway facts, the
//! request body limit, activity probes, and (with the `import` feature) the
//! gateway's import service and Meshy account.

use std::sync::{Arc, OnceLock};

use axum::{Router, middleware};
use tower_http::trace::TraceLayer;

use super::http_limits::rate_limit_middleware;
use super::state::GatewayState;

/// Returns `true` while work the extension accepted is still running; the
/// gateway then reports itself busy (`/v1/activity`, MCP `lifecycle`), so it is
/// not stopped for idleness or an update in the middle of it.
pub type ActivityProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// A group of routes the gateway serves on its loopback listener only.
pub trait LoopbackExtension: Send + Sync {
    /// Path the routes are nested under, e.g. `"/example/v1"`.
    fn mount_prefix(&self) -> &str;

    /// Build the routes. Called once each time a gateway builds its loopback
    /// router.
    fn router(&self, context: &ExtensionContext) -> Router;
}

/// Facts about the running gateway an extension may report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayInfo {
    /// Gateway version (`meshy-dcc` release).
    pub version: String,
    /// Port of the loopback listener; `0` before it is bound.
    pub port: u16,
    /// Whether the gateway stays up without connected DCC instances.
    pub persistent: bool,
    /// Whether this is the standalone gateway rather than one hosted by a DCC.
    pub standalone: bool,
}

/// What an extension gets from the gateway that mounts it.
#[derive(Clone)]
pub struct ExtensionContext {
    state: GatewayState,
}

impl ExtensionContext {
    pub(crate) fn new(state: GatewayState) -> Self {
        Self { state }
    }

    /// Facts about this gateway.
    #[must_use]
    pub fn gateway_info(&self) -> GatewayInfo {
        GatewayInfo {
            version: self.state.server_version.clone(),
            port: self.state.own_port,
            persistent: self.state.gateway_persist,
            standalone: self.state.adapter_dcc.as_deref() == Some("gateway"),
        }
    }

    /// The gateway-wide request body limit in bytes.
    #[must_use]
    pub fn body_max_bytes(&self) -> usize {
        self.state.ingress.limits().body_max_bytes
    }

    /// Count `probe` in this gateway's activity check.
    pub fn register_activity_probe(&self, probe: ActivityProbe) {
        self.state.ingress.register_activity_probe(probe);
    }

    /// Whether `host` (a `Host` header value) names this gateway: a loopback
    /// name, an IP literal, or a host allowed by
    /// `MESHY_DCC_GATEWAY_ALLOWED_HOSTS`. Lets an extension refuse browser
    /// requests that arrive through DNS rebinding.
    #[must_use]
    pub fn host_allowed(&self, host: &str) -> bool {
        super::origin_guard::host_allowed(host)
    }

    /// Whether `host` is an exact loopback authority (`127.0.0.1:<port>`,
    /// `localhost:<port>`, or `[::1]:<port>` with a valid non-leading-zero
    /// port 1..=65535). `MESHY_DCC_GATEWAY_ALLOWED_HOSTS`, other loopback
    /// names, and non-loopback IPs are never accepted.
    #[must_use]
    pub fn is_exact_loopback_host(&self, host: &str) -> bool {
        super::origin_guard::is_exact_loopback_authority(host)
    }

    /// A new import service for this gateway, with its own jobs. Downloads
    /// only from the Meshy CDN allowlist and redeems import tickets with
    /// [`Self::account`].
    #[cfg(feature = "import")]
    #[must_use]
    pub fn import_service(&self) -> super::import::ImportService {
        super::import::ImportService::for_gateway(&self.state)
    }

    /// This gateway's Meshy account: its credentials and the browser
    /// sign-ins that connect it, shared with the management page.
    #[cfg(feature = "import")]
    #[must_use]
    pub fn account(&self) -> super::account::GatewayAccount {
        super::account::GatewayAccount::for_gateway(&self.state)
    }

    /// The middleware chain of the gateway that mounts the extension.
    #[cfg(all(test, feature = "admin"))]
    pub(crate) fn middleware_chain(&self) -> &super::middleware::MiddlewareChain {
        &self.state.middleware_chain
    }
}

fn registry() -> &'static parking_lot::RwLock<Vec<Arc<dyn LoopbackExtension>>> {
    static REGISTRY: OnceLock<parking_lot::RwLock<Vec<Arc<dyn LoopbackExtension>>>> =
        OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

/// Serve `extension` on the loopback listener of every gateway this process
/// starts from now on. A later registration for the same prefix replaces the
/// earlier one.
pub fn register_loopback_extension(extension: Arc<dyn LoopbackExtension>) {
    let mut extensions = registry().write();
    extensions.retain(|existing| existing.mount_prefix() != extension.mount_prefix());
    extensions.push(extension);
}

/// Stop serving the extension registered for `prefix` on gateways started
/// from now on.
#[cfg(test)]
pub(crate) fn unregister_loopback_extension(prefix: &str) {
    registry()
        .write()
        .retain(|existing| existing.mount_prefix() != prefix);
}

/// The extensions registered with [`register_loopback_extension`].
#[must_use]
pub fn registered_loopback_extensions() -> Vec<Arc<dyn LoopbackExtension>> {
    registry().read().clone()
}

/// Nest each extension's routes into `router` (the loopback listener's
/// router), behind the gateway's rate limit and request tracing.
pub fn mount_loopback_extensions(
    mut router: Router,
    state: &GatewayState,
    extensions: &[Arc<dyn LoopbackExtension>],
) -> Router {
    let ingress = state.ingress.clone();
    let rate_limit_enabled = ingress.limits().rate_limit_per_minute_per_ip > 0;
    let context = ExtensionContext::new(state.clone());
    for extension in extensions {
        let mut routes = extension.router(&context);
        if rate_limit_enabled {
            routes = routes.layer(middleware::from_fn_with_state(
                ingress.clone(),
                rate_limit_middleware,
            ));
        }
        router = router.nest(
            extension.mount_prefix(),
            routes.layer(TraceLayer::new_for_http()),
        );
    }
    router
}
