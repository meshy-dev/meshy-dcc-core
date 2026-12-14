//! Short-TTL per-instance readiness cache for steady-state backend calls.
//!
//! Avoids issuing a redundant serial `GET /v1/readyz` probe before every
//! back-to-back non-job tool call to the same live instance while preserving
//! fail-closed invalidation on any call failure, URL change, deregistration,
//! or unhealthy transition.

use std::time::{Duration, Instant};

use dashmap::DashMap;
use uuid::Uuid;

/// Default validity window for a verified readiness probe.
pub const DEFAULT_READINESS_CACHE_TTL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
struct CachedReadiness {
    endpoint_url: String,
    verified_at: Instant,
}

/// Thread-safe, per-instance short-TTL readiness cache.
#[derive(Debug)]
pub struct ReadinessCache {
    entries: DashMap<Uuid, CachedReadiness>,
    ttl: Duration,
}

impl Default for ReadinessCache {
    fn default() -> Self {
        Self::new(DEFAULT_READINESS_CACHE_TTL)
    }
}

impl ReadinessCache {
    #[must_use]
    pub fn new(ttl: Duration) -> Self {
        Self {
            entries: DashMap::new(),
            ttl,
        }
    }

    /// Returns `true` when `instance_id` has a non-expired readiness entry
    /// matching `endpoint_url`.
    #[must_use]
    pub fn is_fresh(&self, instance_id: Uuid, endpoint_url: &str) -> bool {
        self.is_fresh_at(instance_id, endpoint_url, Instant::now())
    }

    fn is_fresh_at(&self, instance_id: Uuid, endpoint_url: &str, now: Instant) -> bool {
        let Some(entry) = self.entries.get(&instance_id) else {
            return false;
        };
        if entry.endpoint_url != endpoint_url {
            return false;
        }
        now.saturating_duration_since(entry.verified_at) < self.ttl
    }

    /// Record a freshly verified readiness probe for `(instance_id, endpoint_url)`.
    #[cfg(test)]
    pub fn mark_ready(&self, instance_id: Uuid, endpoint_url: impl Into<String>) {
        self.mark_ready_at(instance_id, endpoint_url, Instant::now());
    }

    /// Record a verified readiness probe timestamped at `at` (when the probe
    /// succeeded, not when a potentially long-running tool call completed).
    ///
    /// Ignores already-expired timestamps and avoids overwriting a newer
    /// verification for the same endpoint URL.
    pub fn mark_ready_at(&self, instance_id: Uuid, endpoint_url: impl Into<String>, at: Instant) {
        if Instant::now().saturating_duration_since(at) >= self.ttl {
            return;
        }
        let endpoint_url = endpoint_url.into();
        self.entries
            .entry(instance_id)
            .and_modify(|existing| {
                if existing.endpoint_url != endpoint_url || at >= existing.verified_at {
                    existing.endpoint_url.clone_from(&endpoint_url);
                    existing.verified_at = at;
                }
            })
            .or_insert(CachedReadiness {
                endpoint_url,
                verified_at: at,
            });
    }

    /// Immediately evict `instance_id` so the next call re-probes readiness.
    pub fn evict(&self, instance_id: Uuid) {
        self.entries.remove(&instance_id);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_within_ttl_and_stale_after_expiry_or_url_change() {
        let cache = ReadinessCache::new(Duration::from_secs(1));
        let id = Uuid::new_v4();
        let url_a = "http://127.0.0.1:18801/mcp";
        let url_b = "http://127.0.0.1:18802/mcp";
        let t0 = Instant::now();

        assert!(!cache.is_fresh_at(id, url_a, t0));
        cache.mark_ready_at(id, url_a, t0);

        assert!(cache.is_fresh_at(id, url_a, t0 + Duration::from_millis(500)));
        assert!(!cache.is_fresh_at(id, url_b, t0 + Duration::from_millis(500)));
        assert!(!cache.is_fresh_at(id, url_a, t0 + Duration::from_secs(1)));
    }

    #[test]
    fn evict_invalidates_entry_immediately() {
        let cache = ReadinessCache::new(Duration::from_secs(10));
        let id = Uuid::new_v4();
        let url = "http://127.0.0.1:18801/mcp";

        cache.mark_ready(id, url);
        assert!(cache.is_fresh(id, url));

        cache.evict(id);
        assert!(!cache.is_fresh(id, url));
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn mark_ready_at_ignores_expired_timestamp_and_preserves_newer_entry() {
        let cache = ReadinessCache::new(Duration::from_millis(50));
        let id = Uuid::new_v4();
        let url = "http://127.0.0.1:18801/mcp";

        let old = Instant::now();
        std::thread::sleep(Duration::from_millis(70));
        cache.mark_ready_at(id, url, old);
        assert!(!cache.is_fresh(id, url));
        assert_eq!(cache.len(), 0);

        let cache = ReadinessCache::new(Duration::from_secs(10));
        let t1 = Instant::now();
        std::thread::sleep(Duration::from_millis(5));
        let t2 = Instant::now();
        cache.mark_ready_at(id, url, t2);
        cache.mark_ready_at(id, url, t1);
        assert!(cache.is_fresh_at(id, url, t2 + Duration::from_secs(9)));
        assert!(!cache.is_fresh_at(id, url, t2 + Duration::from_secs(10)));
    }
}
