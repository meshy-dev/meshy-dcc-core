//! Typed gateway sub-state views (issue #839).
//!
//! These views let handlers depend on only the discovery, routing, eventing,
//! or server-identity slice they need while `GatewayState` continues to own
//! the backwards-compatible concrete fields.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::{RwLock, broadcast, watch};

use crate::gateway::event_log::EventLog;
use crate::gateway::http_registration::HttpInstanceRegistry;
use crate::gateway::mdns_registration::MdnsInstanceRegistry;
use crate::gateway::middleware::MiddlewareChain;
use crate::gateway::relay_registration::RelayInstanceRegistry;
use crate::gateway::resilience::GatewayResilienceState;
use meshy_dcc_gateway_core::PendingCall;
use meshy_dcc_lifecycle::application::local_instance::{
    transition_live_rows, with_transition_rows,
};
use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::{
    GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry, ServiceStatus,
};
use uuid::Uuid;

const ROLE_METADATA_KEY: &str = "meshy_dcc_role";
const ROLE_PER_DCC_SIDECAR: &str = "per-dcc-sidecar";

// ─── Sub-state structs (issue #839) ─────────────────────────────────────────
//
// Each sub-state is a *typed view* over the subset of [`GatewayState`] that a
// given responsibility needs. They borrow from the parent state, so they are
// zero-cost to construct (no Arc bumps, no clones of non-shareable data).

/// Discovery / liveness view over gateway state (issue #839).
///
/// Handlers that only need to inspect the registry — e.g. `list_dcc_instances`,
/// the `live_instances` / `all_instances` helpers, and capability refresh —
/// should depend on this sub-state instead of the full [`GatewayState`].
#[derive(Clone, Copy)]
pub struct DiscoveryState<'a> {
    /// Shared read/write handle on the file-backed service registry.
    pub registry: &'a Arc<FileRegistry>,
    /// Shared in-memory registration source for remote HTTP-registered rows.
    pub http_instance_registry: &'a Arc<parking_lot::RwLock<HttpInstanceRegistry>>,
    /// Shared in-memory source for LAN mDNS-discovered rows.
    pub mdns_instance_registry: &'a Arc<parking_lot::RwLock<MdnsInstanceRegistry>>,
    /// Shared in-memory source for tunnel-relay-discovered rows.
    pub relay_instance_registry: &'a Arc<parking_lot::RwLock<RelayInstanceRegistry>>,
    /// Heartbeat-age after which a registry row is considered stale.
    pub stale_timeout: Duration,
    /// When `false` (default), instances advertising `dcc_type == "unknown"`
    /// are filtered from [`GatewayState::live_instances`]. Issue #555.
    pub allow_unknown_tools: bool,
    /// Gateway facade host; used together with `own_port` to filter the
    /// gateway's own self-row out of fan-out targets (issue #419).
    pub own_host: &'a str,
    /// Gateway facade port; pair of `own_host`.
    pub own_port: u16,
}

/// Routing / dispatch view over gateway state (issue #839).
///
/// Covers the per-call plumbing: outgoing HTTP, per-backend timeouts, retry
/// and circuit policy, and the in-flight pending-call table used so
/// `notifications/cancelled` can reach the correct backend (issue #321 / #314).
#[derive(Clone, Copy)]
pub struct RoutingState<'a> {
    /// Shared reqwest client reused across all backend calls.
    pub http_client: &'a reqwest::Client,
    /// Instance-owned retry policy and circuit-breaker observations.
    pub resilience: &'a Arc<GatewayResilienceState>,
    /// Per-backend request timeout for gateway fan-out calls (issue #314).
    pub backend_timeout: Duration,
    /// Longer timeout applied when the outbound `tools/call` is async-opt-in
    /// (issue #321).
    pub async_dispatch_timeout: Duration,
    /// Gateway wait-for-terminal passthrough timeout (issue #321).
    pub wait_terminal_timeout: Duration,
    /// In-flight forwarded tool calls keyed by gateway-side JSON-RPC id.
    pub pending_calls: &'a Arc<RwLock<HashMap<String, PendingCall>>>,
    /// Backend SSE multiplexer (issue #320).
    pub subscriber: &'a crate::gateway::sse_subscriber::SubscriberManager,
    /// Pluggable middleware chain applied to every `tools/call` dispatch
    /// (issue #770).
    pub middleware_chain: &'a Arc<MiddlewareChain>,
}

/// Eventing view over gateway state (issue #839).
///
/// Handlers that fan gateway-originated notifications out (instance watcher,
/// backend SSE subscriber, resource subscriptions, contention event log)
/// depend on just this sub-state.
#[derive(Clone, Copy)]
pub struct EventState<'a> {
    /// Broadcast channel for server-initiated MCP notifications pushed to SSE
    /// clients.
    pub events_tx: &'a Arc<broadcast::Sender<String>>,
    /// Per-session resource subscriptions keyed by `Mcp-Session-Id`.
    pub resource_subscriptions: &'a Arc<RwLock<HashMap<String, HashSet<String>>>>,
    /// Gateway-scoped capability index (issue #653).
    pub capability_index: &'a Arc<crate::gateway::capability::CapabilityIndex>,
    /// Contention event log (issue #766), exposed as the MCP resource
    /// `resources://gateway/events`.
    pub event_log: &'a Arc<EventLog>,
}

/// Identity / protocol view over gateway state (issue #839).
///
/// Covers non-routable metadata: server identity strings, the negotiated MCP
/// protocol version, adapter identity for version-aware election
/// (issue maya#137), and the voluntary-yield channel.
#[derive(Clone, Copy)]
pub struct ServerState<'a> {
    /// Gateway server name reported via MCP `initialize`.
    pub server_name: &'a str,
    /// Gateway server version.
    pub server_version: &'a str,
    /// Protocol version negotiated during the last `initialize` handshake.
    pub protocol_version: &'a Arc<RwLock<Option<String>>>,
    /// Adapter package version advertised on the `__gateway__` sentinel
    /// (issue maya#137).
    pub adapter_version: Option<&'a str>,
    /// DCC type the adapter is bound to (issue maya#137).
    pub adapter_dcc: Option<&'a str>,
    /// Voluntary-yield channel: sending `true` triggers graceful shutdown so
    /// a higher-version challenger can take over.
    pub yield_tx: &'a Arc<watch::Sender<bool>>,
}

impl<'a> DiscoveryState<'a> {
    /// See [`GatewayState::live_instances`].
    pub fn live_instances(&self, registry: &FileRegistry) -> Vec<ServiceEntry> {
        self.live_instances_from(with_transition_rows(
            registry.list_all(),
            transition_rows(registry.registry_dir()),
        ))
    }

    pub async fn live_instances_async(&self) -> Vec<ServiceEntry> {
        let entries = self.registry.list_all_async().await.unwrap_or_default();
        let transition = transition_live_rows_async(self.registry.registry_dir()).await;
        self.live_instances_from(with_transition_rows(entries, transition))
    }

    fn live_instances_from(&self, file_entries: Vec<ServiceEntry>) -> Vec<ServiceEntry> {
        let filtered: Vec<ServiceEntry> = file_entries
            .iter()
            .filter(|e| {
                e.dcc_type != GATEWAY_SENTINEL_DCC_TYPE
                    && !e.is_stale(self.stale_timeout)
                    && !matches!(
                        e.status,
                        ServiceStatus::ShuttingDown
                            | ServiceStatus::Unreachable
                            | ServiceStatus::Booting
                            | ServiceStatus::Stale
                    )
                    && !crate::gateway::is_own_instance(e, self.own_host, self.own_port)
                    && (self.allow_unknown_tools || !e.dcc_type.eq_ignore_ascii_case("unknown"))
            })
            .cloned()
            .collect();

        prefer_live_sidecars(self.merge_remote_entries(filtered, &file_entries, false))
    }

    /// See [`GatewayState::all_instances`].
    pub fn all_instances(&self, registry: &FileRegistry) -> Vec<ServiceEntry> {
        self.all_instances_from(with_transition_rows(
            registry.list_all(),
            transition_rows(registry.registry_dir()),
        ))
    }

    pub async fn all_instances_async(&self) -> Vec<ServiceEntry> {
        let entries = self.registry.list_all_async().await.unwrap_or_default();
        let transition = transition_live_rows_async(self.registry.registry_dir()).await;
        self.all_instances_from(with_transition_rows(entries, transition))
    }

    fn all_instances_from(&self, file_entries: Vec<ServiceEntry>) -> Vec<ServiceEntry> {
        let filtered = file_entries
            .iter()
            .filter(|e| {
                e.dcc_type != GATEWAY_SENTINEL_DCC_TYPE
                    && !crate::gateway::is_own_instance(e, self.own_host, self.own_port)
            })
            .cloned()
            .collect();
        self.merge_remote_entries(filtered, &file_entries, true)
    }

    /// See [`GatewayState::read_alive_instances`].
    pub fn read_alive_instances(
        &self,
        registry: &FileRegistry,
    ) -> meshy_dcc_transport::TransportResult<(Vec<ServiceEntry>, usize)> {
        let (raw, evicted) = registry.read_alive()?;
        let transition = transition_rows(registry.registry_dir());
        let raw = with_transition_rows(raw, transition.clone());
        let filtered = raw
            .into_iter()
            .filter(|e| {
                e.dcc_type != GATEWAY_SENTINEL_DCC_TYPE
                    && !crate::gateway::is_own_instance(e, self.own_host, self.own_port)
            })
            .collect();
        let file_entries = with_transition_rows(registry.list_all(), transition);
        Ok((
            self.merge_remote_entries(filtered, &file_entries, true),
            evicted,
        ))
    }

    pub async fn read_alive_instances_async(
        &self,
    ) -> meshy_dcc_transport::TransportResult<(Vec<ServiceEntry>, usize)> {
        let (raw, evicted) = self.registry.read_alive_async().await?;
        let transition = transition_live_rows_async(self.registry.registry_dir()).await;
        let raw = with_transition_rows(raw, transition);
        let file_entries = raw.clone();
        let filtered = raw
            .into_iter()
            .filter(|e| {
                e.dcc_type != GATEWAY_SENTINEL_DCC_TYPE
                    && !crate::gateway::is_own_instance(e, self.own_host, self.own_port)
            })
            .collect();
        Ok((
            self.merge_remote_entries(filtered, &file_entries, true),
            evicted,
        ))
    }

    fn merge_remote_entries(
        &self,
        file_entries: Vec<ServiceEntry>,
        file_pool_entries: &[ServiceEntry],
        include_unknown: bool,
    ) -> Vec<ServiceEntry> {
        let mdns_entries = if include_unknown {
            self.mdns_instance_registry
                .read()
                .all_entries(SystemTime::now())
        } else {
            self.mdns_instance_registry
                .read()
                .live_entries(SystemTime::now())
                .into_iter()
                .filter(|entry| {
                    self.allow_unknown_tools || !entry.dcc_type.eq_ignore_ascii_case("unknown")
                })
                .collect()
        };
        let relay_entries = if include_unknown {
            self.relay_instance_registry
                .read()
                .all_entries(SystemTime::now())
        } else {
            self.relay_instance_registry
                .read()
                .live_entries(SystemTime::now())
                .into_iter()
                .filter(|entry| {
                    self.allow_unknown_tools || !entry.dcc_type.eq_ignore_ascii_case("unknown")
                })
                .collect()
        };
        let http_entries = if include_unknown {
            self.http_instance_registry
                .read()
                .all_entries(SystemTime::now())
        } else {
            self.http_instance_registry
                .read()
                .live_entries(SystemTime::now())
                .into_iter()
                .filter(|entry| {
                    self.allow_unknown_tools || !entry.dcc_type.eq_ignore_ascii_case("unknown")
                })
                .collect()
        };
        let mut entries =
            merge_gateway_sources(file_entries, mdns_entries, relay_entries, http_entries);
        let now = SystemTime::now();
        apply_file_pool_states(&mut entries, file_pool_entries, now);
        for entry in &mut entries {
            entry.clear_expired_lease(now);
        }
        entries
    }
}

/// Health verdicts for rows read from the transition registry. The gateway
/// only reads that registry, so the status the health task would write to a
/// row of its own registry is kept here, keyed by instance.
static TRANSITION_STATUS: std::sync::LazyLock<parking_lot::Mutex<HashMap<Uuid, ServiceStatus>>> =
    std::sync::LazyLock::new(Default::default);

/// Record the health task's latest verdict for a transition-registry row.
pub(crate) fn set_transition_status(instance_id: Uuid, status: ServiceStatus) {
    TRANSITION_STATUS.lock().insert(instance_id, status);
}

/// Forget verdicts for instances no longer in the transition registry.
pub(crate) fn retain_transition_statuses(live: &HashSet<Uuid>) {
    TRANSITION_STATUS.lock().retain(|id, _| live.contains(id));
}

fn with_transition_status(mut rows: Vec<ServiceEntry>) -> Vec<ServiceEntry> {
    let statuses = TRANSITION_STATUS.lock();
    for row in &mut rows {
        if let Some(status) = statuses.get(&row.instance_id) {
            row.status = *status;
        }
    }
    rows
}

/// Live rows of the transition registry of `registry_dir`, with the health
/// task's verdicts applied.
fn transition_rows(registry_dir: &std::path::Path) -> Vec<ServiceEntry> {
    with_transition_status(transition_live_rows(registry_dir))
}

/// [`transition_rows`] off the async runtime's worker threads.
pub(crate) async fn transition_live_rows_async(
    registry_dir: &std::path::Path,
) -> Vec<ServiceEntry> {
    if meshy_dcc_paths::transition_registry_dir(registry_dir).is_none() {
        return Vec::new();
    }
    let registry_dir = registry_dir.to_path_buf();
    tokio::task::spawn_blocking(move || transition_rows(&registry_dir))
        .await
        .unwrap_or_default()
}

/// Merge discovery sources with deterministic conflict resolution:
/// HTTP > relay > mDNS > file.
pub(crate) fn merge_gateway_sources(
    mut file_entries: Vec<ServiceEntry>,
    mdns_entries: Vec<ServiceEntry>,
    relay_entries: Vec<ServiceEntry>,
    http_entries: Vec<ServiceEntry>,
) -> Vec<ServiceEntry> {
    let http_ids: HashSet<_> = http_entries.iter().map(|entry| entry.instance_id).collect();
    let relay_ids: HashSet<_> = relay_entries
        .iter()
        .map(|entry| entry.instance_id)
        .collect();
    let mdns_ids: HashSet<_> = mdns_entries.iter().map(|entry| entry.instance_id).collect();

    file_entries.retain(|entry| {
        !mdns_ids.contains(&entry.instance_id)
            && !relay_ids.contains(&entry.instance_id)
            && !http_ids.contains(&entry.instance_id)
    });

    let mut mdns_entries: Vec<_> = mdns_entries
        .into_iter()
        .filter(|entry| {
            !relay_ids.contains(&entry.instance_id) && !http_ids.contains(&entry.instance_id)
        })
        .collect();
    let mut relay_entries: Vec<_> = relay_entries
        .into_iter()
        .filter(|entry| !http_ids.contains(&entry.instance_id))
        .collect();

    file_entries.append(&mut mdns_entries);
    file_entries.append(&mut relay_entries);
    file_entries.extend(http_entries);
    file_entries
}

fn apply_file_pool_states(
    entries: &mut [ServiceEntry],
    file_entries: &[ServiceEntry],
    now: SystemTime,
) {
    let file_pool_states = file_entries
        .iter()
        .map(|entry| (entry.instance_id, FilePoolState::from_entry(entry, now)))
        .collect::<HashMap<_, _>>();
    for entry in entries {
        if let Some(pool) = file_pool_states.get(&entry.instance_id) {
            pool.apply_to(entry);
        }
    }
}

/// Pool coordination lives in FileRegistry even when a remote registration
/// supplies the preferred transport route for the same instance UUID.
struct FilePoolState {
    capacity: u32,
    lease_owner: Option<String>,
    current_job_id: Option<String>,
    lease_expires_at: Option<SystemTime>,
}

impl FilePoolState {
    fn from_entry(entry: &ServiceEntry, now: SystemTime) -> Self {
        if let Some(owner) = entry.active_lease_owner(now) {
            return Self {
                capacity: entry.capacity,
                lease_owner: Some(owner.to_string()),
                current_job_id: entry.current_job_id.clone(),
                lease_expires_at: entry.lease_expires_at,
            };
        }
        Self {
            capacity: entry.capacity,
            lease_owner: None,
            current_job_id: None,
            lease_expires_at: None,
        }
    }

    fn apply_to(&self, entry: &mut ServiceEntry) {
        entry.capacity = self.capacity;
        if self.lease_owner.is_some() {
            entry.lease_owner.clone_from(&self.lease_owner);
            entry.current_job_id.clone_from(&self.current_job_id);
            entry.lease_expires_at = self.lease_expires_at;
            entry.status = ServiceStatus::Busy;
        }
    }
}

fn is_per_dcc_sidecar(entry: &ServiceEntry) -> bool {
    entry
        .metadata
        .get(ROLE_METADATA_KEY)
        .is_some_and(|role| role == ROLE_PER_DCC_SIDECAR)
}

fn sidecar_owner_key(entry: &ServiceEntry) -> Option<(String, u32)> {
    entry
        .host_pid
        .or(entry.pid)
        .map(|pid| (entry.dcc_type.to_ascii_lowercase(), pid))
}

fn prefer_live_sidecars(entries: Vec<ServiceEntry>) -> Vec<ServiceEntry> {
    let sidecar_owners: HashSet<(String, u32)> = entries
        .iter()
        .filter(|entry| is_per_dcc_sidecar(entry))
        .filter_map(sidecar_owner_key)
        .collect();

    if sidecar_owners.is_empty() {
        return entries;
    }

    entries
        .into_iter()
        .filter(|entry| {
            is_per_dcc_sidecar(entry)
                || sidecar_owner_key(entry).is_none_or(|owner| !sidecar_owners.contains(&owner))
        })
        .collect()
}
