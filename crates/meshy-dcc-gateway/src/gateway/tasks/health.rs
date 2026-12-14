use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::{
    GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry, ServiceStatus,
};

use crate::gateway::instance_diagnostics::InstanceDiagnosticsStore;
use crate::gateway::state::ReadinessCache;

/// Configuration for the health-check task.
pub(crate) struct HealthCheckConfig {
    pub own_host: String,
    pub own_port: u16,
    pub health_check_interval_secs: u64,
    pub health_check_failures: u32,
    pub readiness_cache: Arc<ReadinessCache>,
    #[cfg(feature = "prometheus")]
    pub metrics: Arc<crate::gateway::event_log::GatewayMetrics>,
}

fn port_zero_boot_reason(entry: &ServiceEntry) -> String {
    entry
        .metadata
        .get("failure_reason")
        .cloned()
        .unwrap_or_else(|| "sidecar listener has not published an MCP port yet".to_string())
}

/// Spawn the periodic backend health-check task (issues #556 / #854).
pub(crate) fn spawn_health_check_task(
    registry: Arc<FileRegistry>,
    http_client: reqwest::Client,
    event_log: Arc<crate::gateway::event_log::EventLog>,
    instance_diagnostics: Arc<InstanceDiagnosticsStore>,
    cfg: HealthCheckConfig,
) -> tokio::task::JoinHandle<()> {
    let effective_interval_secs = std::env::var("MESHY_DCC_GATEWAY_HEALTH_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(cfg.health_check_interval_secs);
    let effective_failures = std::env::var("MESHY_DCC_GATEWAY_HEALTH_FAILURES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(cfg.health_check_failures);

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(effective_interval_secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut failure_counts: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();
        let mut port_zero_seen: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        loop {
            interval.tick().await;
            // Rows of the transition registry are probed too. That registry
            // is only read, so their verdicts are kept in memory instead.
            let primary = registry.list_all_async().await.unwrap_or_default();
            let primary_ids: HashSet<_> = primary.iter().map(|e| e.instance_id).collect();
            let transition =
                crate::gateway::state::transition_live_rows_async(registry.registry_dir()).await;
            let transition_ids: HashSet<_> = transition
                .iter()
                .map(|e| e.instance_id)
                .filter(|id| !primary_ids.contains(id))
                .collect();
            crate::gateway::state::retain_transition_statuses(&transition_ids);
            let entries = {
                meshy_dcc_lifecycle::application::local_instance::with_transition_rows(
                    primary, transition,
                )
                .into_iter()
                .filter(|e| {
                    e.dcc_type != GATEWAY_SENTINEL_DCC_TYPE
                        && !crate::gateway::is_own_instance(e, &cfg.own_host, cfg.own_port)
                })
                .collect::<Vec<_>>()
            };
            let set_status = |entry: &ServiceEntry, status: ServiceStatus| {
                let registry = registry.clone();
                let entry = entry.clone();
                let in_transition = transition_ids.contains(&entry.instance_id);
                async move {
                    if in_transition {
                        crate::gateway::state::set_transition_status(entry.instance_id, status);
                        return true;
                    }
                    registry
                        .update_status_if_unchanged_async(entry, status)
                        .await
                        .unwrap_or(false)
                }
            };

            let probe_results: std::collections::HashMap<String, _> = {
                let client = &http_client;
                futures::future::join_all(entries.iter().filter(|e| e.port != 0).map(|e| {
                    let key = format!("{}:{}", e.dcc_type, e.instance_id);
                    let url = crate::gateway::backend_client::readiness_probe_url(e);
                    async move {
                        (
                            key,
                            crate::gateway::backend_client::probe_mcp_readiness_with_reason(
                                client,
                                &url,
                                Duration::from_secs(5),
                            )
                            .await,
                        )
                    }
                }))
                .await
                .into_iter()
                .collect()
            };

            for entry in &entries {
                let key = format!("{}:{}", entry.dcc_type, entry.instance_id);
                let id8 = entry.instance_id.to_string()[..8].to_string();
                if entry.port == 0 {
                    cfg.readiness_cache.evict(entry.instance_id);
                    let first_seen = port_zero_seen.insert(key.clone());
                    failure_counts.remove(&key);
                    if !matches!(entry.status, ServiceStatus::Booting) {
                        if transition_ids.contains(&entry.instance_id) {
                            set_status(entry, ServiceStatus::Booting).await;
                        } else {
                            let _ = registry
                                .update_status_async(entry.key(), ServiceStatus::Booting)
                                .await;
                        }
                    }
                    if first_seen || !matches!(entry.status, ServiceStatus::Booting) {
                        let reason = port_zero_boot_reason(entry);
                        tracing::warn!(
                            dcc_type = %entry.dcc_type,
                            instance_id = %entry.instance_id,
                            reason = %reason,
                            "Health check skipped port=0 backend; keeping row Booting"
                        );
                        crate::gateway::event_log::record_event(
                            &event_log,
                            #[cfg(feature = "prometheus")]
                            &cfg.metrics,
                            crate::gateway::event_log::EventKind::ProbeBooting,
                            &entry.dcc_type,
                            &id8,
                            Some(reason),
                        );
                    }
                    continue;
                }
                port_zero_seen.remove(&key);
                let Some((readiness_report, outcome, failure)) = probe_results.get(&key) else {
                    continue;
                };
                instance_diagnostics.record_probe(
                    entry.instance_id,
                    readiness_report.clone(),
                    failure.clone(),
                );

                if outcome.is_ready() {
                    let recovered_from_failure = failure_counts.remove(&key).is_some();
                    let was_not_available = !matches!(entry.status, ServiceStatus::Available);
                    if (recovered_from_failure || was_not_available)
                        && set_status(entry, ServiceStatus::Available).await
                    {
                        tracing::info!(
                            dcc_type = %entry.dcc_type,
                            instance_id = %entry.instance_id,
                            previous_status = %entry.status,
                            "Readiness probe green — marked Available"
                        );
                    }
                    #[cfg(feature = "prometheus")]
                    cfg.metrics.inc_probe("ready");
                    continue;
                }

                if outcome.is_alive() {
                    cfg.readiness_cache.evict(entry.instance_id);
                    if !matches!(entry.status, ServiceStatus::Booting)
                        && set_status(entry, ServiceStatus::Booting).await
                    {
                        tracing::info!(
                            dcc_type = %entry.dcc_type,
                            instance_id = %entry.instance_id,
                            previous_status = %entry.status,
                            "Backend booting (GET /v1/readyz red) — marked Booting without deregister"
                        );
                        crate::gateway::event_log::record_event(
                            &event_log,
                            #[cfg(feature = "prometheus")]
                            &cfg.metrics,
                            crate::gateway::event_log::EventKind::ProbeBooting,
                            &entry.dcc_type,
                            &id8,
                            None,
                        );
                    }
                    failure_counts.remove(&key);
                    continue;
                }

                cfg.readiness_cache.evict(entry.instance_id);
                let count = {
                    let c = failure_counts.entry(key.clone()).or_insert(0);
                    *c = c.saturating_add(1);
                    *c
                };
                tracing::warn!(
                    dcc_type = %entry.dcc_type,
                    instance_id = %entry.instance_id,
                    consecutive_failures = count,
                    "Health check failed"
                );

                if count >= effective_failures {
                    let _ = set_status(entry, ServiceStatus::Unreachable).await;
                    crate::gateway::event_log::record_event(
                        &event_log,
                        #[cfg(feature = "prometheus")]
                        &cfg.metrics,
                        crate::gateway::event_log::EventKind::ProbeUnreachable,
                        &entry.dcc_type,
                        &id8,
                        Some(format!("{} consecutive failures", count)),
                    );
                }

                // A transport/readiness timeout is not proof that the DCC
                // process died: a monolithic host-main call can temporarily
                // starve HTTP while the independent registry heartbeat and
                // owner sentinel remain valid. Keep the row Unreachable so
                // agents can rediscover/retry it. Owner-lock/PID pruning and
                // remote-registration TTL are the authoritative death tests.
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshy_dcc_transport::discovery::types::ServiceEntry;
    use tempfile::tempdir;

    #[tokio::test]
    async fn port_zero_rows_stay_booting_and_are_not_deregistered() {
        let dir = tempdir().unwrap();
        let registry = Arc::new(FileRegistry::new(dir.path()).unwrap());
        let mut entry = ServiceEntry::new("3dsmax", "127.0.0.1", 0);
        entry
            .metadata
            .insert("failure_reason".into(), "host-rpc connect failed".into());
        let key = entry.key();
        {
            let reg = &registry;
            reg.register(entry).unwrap();
        }

        let event_log = Arc::new(crate::gateway::event_log::EventLog::new());
        let handle = spawn_health_check_task(
            registry.clone(),
            reqwest::Client::new(),
            event_log.clone(),
            Arc::new(InstanceDiagnosticsStore::new()),
            HealthCheckConfig {
                own_host: "127.0.0.1".into(),
                own_port: 19765,
                health_check_interval_secs: 60,
                health_check_failures: 1,
                readiness_cache: Arc::new(ReadinessCache::default()),
                #[cfg(feature = "prometheus")]
                metrics: Arc::new(crate::gateway::event_log::GatewayMetrics::new()),
            },
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let row = {
                let reg = &registry;
                reg.get(&key)
            };
            if let Some(row) = row
                && row.status == ServiceStatus::Booting
                && event_log
                    .recent_events(10)
                    .iter()
                    .any(|event| event.event == crate::gateway::event_log::EventKind::ProbeBooting)
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "port=0 row was not marked Booting in time"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        handle.abort();

        let reg = &registry;
        let row = reg.get(&key).expect("port=0 row must remain registered");
        assert_eq!(row.status, ServiceStatus::Booting);
        assert_eq!(row.port, 0);
        assert!(
            !event_log
                .recent_events(10)
                .iter()
                .any(|event| event.event == crate::gateway::event_log::EventKind::AutoDeregister)
        );
    }

    /// Roblox 10-18: an in-process gateway's health tick and the instance's
    /// heartbeat share a 5 s phase, so the heartbeat lands inside every probe.
    /// The fake backend refreshes the row while answering the probe; the ready
    /// row must still leave Booting.
    #[tokio::test]
    async fn ready_backend_leaves_booting_although_owner_heartbeats_during_probe() {
        let dir = tempdir().unwrap();
        let registry = Arc::new(FileRegistry::new(dir.path()).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut entry = ServiceEntry::new("roblox", "127.0.0.1", port);
        entry.status = ServiceStatus::Booting;
        let key = entry.key();
        registry.register(entry).unwrap();

        let (owner, owner_key) = (registry.clone(), key.clone());
        let app = axum::Router::new().route(
            "/health",
            axum::routing::get(move || {
                let (owner, owner_key) = (owner.clone(), owner_key.clone());
                async move {
                    owner.heartbeat_async(owner_key).await.unwrap();
                    "ok"
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let handle = spawn_health_check_task(
            registry.clone(),
            reqwest::Client::new(),
            Arc::new(crate::gateway::event_log::EventLog::new()),
            Arc::new(InstanceDiagnosticsStore::new()),
            HealthCheckConfig {
                own_host: "127.0.0.1".into(),
                own_port: 19765,
                health_check_interval_secs: 1,
                health_check_failures: 2,
                readiness_cache: Arc::new(ReadinessCache::default()),
                #[cfg(feature = "prometheus")]
                metrics: Arc::new(crate::gateway::event_log::GatewayMetrics::new()),
            },
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while registry.get(&key).unwrap().status != ServiceStatus::Available {
            assert!(
                tokio::time::Instant::now() < deadline,
                "ready row stayed Booting while its owner heartbeated"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        handle.abort();
        server.abort();
    }

    #[tokio::test]
    async fn transport_failures_mark_unreachable_without_deregistering_live_owner() {
        let dir = tempdir().unwrap();
        let registry = Arc::new(FileRegistry::new(dir.path()).unwrap());
        let entry = ServiceEntry::new("houdini", "127.0.0.1", 9);
        let key = entry.key();
        {
            let reg = &registry;
            reg.register(entry).unwrap();
        }

        let handle = spawn_health_check_task(
            registry.clone(),
            reqwest::Client::new(),
            Arc::new(crate::gateway::event_log::EventLog::new()),
            Arc::new(InstanceDiagnosticsStore::new()),
            HealthCheckConfig {
                own_host: "127.0.0.1".into(),
                own_port: 19765,
                health_check_interval_secs: 1,
                health_check_failures: 1,
                readiness_cache: Arc::new(ReadinessCache::default()),
                #[cfg(feature = "prometheus")]
                metrics: Arc::new(crate::gateway::event_log::GatewayMetrics::new()),
            },
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        loop {
            let row = registry.get(&key);
            if row
                .as_ref()
                .is_some_and(|row| row.status == ServiceStatus::Unreachable)
            {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(1100)).await;
        handle.abort();

        let row = registry.get(&key);
        assert!(
            row.is_some(),
            "transport failures must not erase a live-owned row"
        );
        assert_eq!(row.unwrap().status, ServiceStatus::Unreachable);
    }

    /// A transition-registry row whose backend does not answer is marked
    /// Unreachable in memory; its file is never written. Runs in a child
    /// process whose home and temp directory point into a sandbox.
    #[tokio::test]
    async fn transition_rows_get_in_memory_health_verdicts() {
        const CHILD: &str = "MESHY_DCC_TEST_TRANSITION_HEALTH_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
            let user =
                Arc::new(FileRegistry::new(home.join(".meshy-dcc").join("registry")).unwrap());
            let legacy_dir = std::env::temp_dir().join("meshy-dcc-registry");
            let legacy = FileRegistry::new(&legacy_dir).unwrap();
            let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let row = ServiceEntry::new("blender", "127.0.0.1", closed_port);
            legacy.register(row.clone()).unwrap();
            let legacy_file = legacy_dir.join("services.json");
            let before = std::fs::read(&legacy_file).unwrap();

            let handle = spawn_health_check_task(
                user.clone(),
                reqwest::Client::new(),
                Arc::new(crate::gateway::event_log::EventLog::new()),
                Arc::new(InstanceDiagnosticsStore::new()),
                HealthCheckConfig {
                    own_host: "127.0.0.1".into(),
                    own_port: 19765,
                    health_check_interval_secs: 60,
                    health_check_failures: 1,
                    readiness_cache: Arc::new(ReadinessCache::default()),
                    #[cfg(feature = "prometheus")]
                    metrics: Arc::new(crate::gateway::event_log::GatewayMetrics::new()),
                },
            );
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let rows =
                    crate::gateway::state::transition_live_rows_async(user.registry_dir()).await;
                if rows.iter().any(|entry| {
                    entry.instance_id == row.instance_id
                        && entry.status == ServiceStatus::Unreachable
                }) {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "transition row was not marked Unreachable"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            handle.abort();
            assert_eq!(std::fs::read(&legacy_file).unwrap(), before);
            return;
        }

        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let temp = home.join("tmp");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&temp).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "gateway::tasks::health::tests::transition_rows_get_in_memory_health_verdicts",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("TMPDIR", &temp)
            .env("TMP", &temp)
            .env("TEMP", &temp)
            .env_remove("MESHY_DCC_REGISTRY_DIR")
            .env_remove("MESHY_DCC_DATA_DIR")
            .env_remove("MESHY_DCC_GATEWAY_HEALTH_INTERVAL_SECS")
            .env_remove("MESHY_DCC_GATEWAY_HEALTH_FAILURES")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
