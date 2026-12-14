//! Short-TTL per-instance readiness cache for steady-state backend calls.
//!
//! Avoids issuing a redundant serial `GET /v1/readyz` probe before every
//! back-to-back non-job tool call to the same live instance while preserving
//! fail-closed invalidation on any call failure, URL change, deregistration,
//! or unhealthy transition.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use uuid::Uuid;

/// Default validity window for a verified readiness probe.
pub const DEFAULT_READINESS_CACHE_TTL: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct CachedReadiness {
    // The allocation identifies this registration, even if the URL is reused.
    endpoint_url: Arc<str>,
    verified_at: Option<Instant>,
}

impl CachedReadiness {
    fn pending(endpoint_url: &str) -> Self {
        Self {
            endpoint_url: Arc::from(endpoint_url),
            verified_at: None,
        }
    }

    fn is_fresh_at(&self, now: Instant, ttl: Duration) -> bool {
        self.verified_at
            .is_some_and(|at| now.saturating_duration_since(at) < ttl)
    }
}

/// A pending probe holds the identity of its cache entry, never a map lock.
#[derive(Debug)]
pub(crate) struct ReadinessProbe<'a> {
    cache: &'a ReadinessCache,
    instance_id: Uuid,
    generation: Option<Arc<str>>,
}

impl ReadinessProbe<'_> {
    /// Publish only after the tool call succeeds, using the probe's timestamp.
    pub(crate) fn mark_ready_at(mut self, at: Instant) {
        self.finish(Some(at));
    }

    fn finish(&mut self, verified_at: Option<Instant>) {
        let Some(generation) = self.generation.take() else {
            return;
        };
        self.cache
            .entries
            .remove_if_mut(&self.instance_id, |_, entry| {
                if !Arc::ptr_eq(&entry.endpoint_url, &generation) {
                    return false;
                }
                if let Some(at) = verified_at.filter(|at| at.elapsed() < self.cache.ttl) {
                    entry.verified_at = entry.verified_at.max(Some(at));
                }
                // Acquiring or releasing a probe for this generation happens under
                // the shard lock. Prune an unverified entry when its last probe ends.
                drop(generation);
                entry.verified_at.is_none() && Arc::strong_count(&entry.endpoint_url) == 1
            });
    }
}

impl Drop for ReadinessProbe<'_> {
    fn drop(&mut self) {
        self.finish(None);
    }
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
        self.entries.get(&instance_id).is_some_and(|entry| {
            entry.endpoint_url.as_ref() == endpoint_url && entry.is_fresh_at(now, self.ttl)
        })
    }

    /// Return `None` on a cache hit. Concurrent misses for one endpoint share
    /// a generation until eviction or a URL change detaches their probes.
    #[must_use]
    pub(crate) fn probe_if_needed(
        &self,
        instance_id: Uuid,
        endpoint_url: &str,
    ) -> Option<ReadinessProbe<'_>> {
        if self.is_fresh(instance_id, endpoint_url) {
            return None;
        }
        let mut entry = self
            .entries
            .entry(instance_id)
            .or_insert_with(|| CachedReadiness::pending(endpoint_url));
        if entry.endpoint_url.as_ref() != endpoint_url {
            *entry = CachedReadiness::pending(endpoint_url);
        }
        // A concurrent probe may have succeeded before we acquired the write lock.
        if entry.is_fresh_at(Instant::now(), self.ttl) {
            return None;
        }
        entry.verified_at = None;
        Some(ReadinessProbe {
            cache: self,
            instance_id,
            generation: Some(entry.endpoint_url.clone()),
        })
    }

    /// Immediately evict `instance_id` so the next call re-probes readiness.
    pub fn evict(&self, instance_id: Uuid) {
        self.entries.remove(&instance_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://127.0.0.1:18801/mcp";
    const OTHER_URL: &str = "http://127.0.0.1:18802/mcp";

    #[test]
    fn fresh_within_ttl_and_stale_after_expiry_or_url_change() {
        let cache = ReadinessCache::new(Duration::from_secs(1));
        let id = Uuid::new_v4();
        let t0 = Instant::now();

        assert!(!cache.is_fresh_at(id, URL, t0));
        cache.probe_if_needed(id, URL).unwrap().mark_ready_at(t0);

        assert!(cache.probe_if_needed(id, URL).is_none());
        assert!(cache.is_fresh_at(id, URL, t0 + Duration::from_millis(500)));
        assert!(!cache.is_fresh_at(id, OTHER_URL, t0 + Duration::from_millis(500)));
        assert!(!cache.is_fresh_at(id, URL, t0 + Duration::from_secs(1)));
    }

    #[test]
    fn evict_invalidates_ready_and_in_flight_entries() {
        let cache = ReadinessCache::new(Duration::from_secs(10));
        let id = Uuid::new_v4();
        let pending = cache.probe_if_needed(id, URL).unwrap();
        cache
            .probe_if_needed(id, URL)
            .unwrap()
            .mark_ready_at(Instant::now());
        assert!(cache.is_fresh(id, URL));

        cache.evict(id);
        pending.mark_ready_at(Instant::now());
        assert!(!cache.is_fresh(id, URL));
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn late_success_cannot_mark_a_new_registration_at_the_same_url_ready() {
        let cache = ReadinessCache::default();
        let id = Uuid::new_v4();
        let old = cache.probe_if_needed(id, URL).unwrap();
        cache.evict(id);
        let replacement = cache.probe_if_needed(id, URL).unwrap();

        old.mark_ready_at(Instant::now());
        assert!(!cache.is_fresh(id, URL));
        replacement.mark_ready_at(Instant::now());
        assert!(cache.is_fresh(id, URL));
    }

    #[test]
    fn late_success_cannot_replace_a_new_endpoint() {
        let cache = ReadinessCache::default();
        let id = Uuid::new_v4();
        let old = cache.probe_if_needed(id, URL).unwrap();
        cache
            .probe_if_needed(id, OTHER_URL)
            .unwrap()
            .mark_ready_at(Instant::now());

        old.mark_ready_at(Instant::now());
        assert!(!cache.is_fresh(id, URL));
        assert!(cache.is_fresh(id, OTHER_URL));
    }

    #[test]
    fn canceled_and_expired_probes_leave_no_pending_entry() {
        let cache = ReadinessCache::default();
        let id = Uuid::new_v4();
        let first = cache.probe_if_needed(id, URL).unwrap();
        let second = cache.probe_if_needed(id, URL).unwrap();
        drop(first);
        assert_eq!(cache.entries.len(), 1);
        drop(second);
        assert!(cache.entries.is_empty());

        let expired = Instant::now() - DEFAULT_READINESS_CACHE_TTL;
        cache
            .probe_if_needed(id, URL)
            .unwrap()
            .mark_ready_at(expired);
        assert!(!cache.is_fresh(id, URL));
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn overlapping_successes_preserve_the_newer_verification() {
        let ttl = Duration::from_secs(10);
        let cache = ReadinessCache::new(ttl);
        let id = Uuid::new_v4();
        let older = cache.probe_if_needed(id, URL).unwrap();
        let newer = cache.probe_if_needed(id, URL).unwrap();
        let t2 = Instant::now();
        let t1 = t2 - Duration::from_secs(1);

        newer.mark_ready_at(t2);
        older.mark_ready_at(t1);
        assert!(cache.is_fresh_at(id, URL, t1 + ttl));
        assert!(!cache.is_fresh_at(id, URL, t2 + ttl));
    }
}
