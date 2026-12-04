//! Local FileRegistry inventory for `meshy-dcc list`.
//!
//! This is the local-mode inventory path: it reads the same core default
//! registry directory used by sidecars and gateway runners, prunes dead rows
//! via `FileRegistry::read_alive`, and formats the result like the gateway
//! `/v1/instances` payload.

use std::path::{Path, PathBuf};

use meshy_dcc_transport::discovery::types::ServiceEntry;
use serde_json::{Value, json};

use crate::application::local_instance;

/// Inventory for `meshy-dcc list`: live rows, and it evicts dead ones.
///
/// When that write path fails, for example on a read-only directory, the list
/// falls back to the snapshot [`inspect_local_instances`] reads without
/// writing, instead of failing: `read_only: true` marks this listing as such
/// a snapshot, nothing is evicted (`evicted: 0`), dead rows are listed under
/// `dead`, and `read_only_reason` carries the write-path error (a read-only
/// directory, or a lock timeout under contention). Rows are classified by the
/// same liveness rule either way. A registry that cannot be read either
/// still fails with the original error.
pub fn list_local_instances(registry_dir: PathBuf) -> anyhow::Result<Value> {
    let (entries, evicted) = match local_instance::live_dcc_entries(&registry_dir) {
        Ok(rows) => rows,
        Err(write_error) => {
            let Ok(mut payload) = inspect_local_instances(registry_dir) else {
                return Err(write_error);
            };
            payload["evicted"] = json!(0);
            payload["read_only_reason"] = json!(format!("{write_error:#}"));
            return Ok(payload);
        }
    };
    let mut payload = inventory(entries, &registry_dir)?;
    payload["evicted"] = json!(evicted);
    Ok(payload)
}

/// Strictly read-only inventory for `meshy-dcc doctor`: the live rows in the
/// same shape as [`list_local_instances`], plus the dead rows under `dead`
/// (summaries). Nothing is evicted, created or rewritten.
pub fn inspect_local_instances(registry_dir: PathBuf) -> anyhow::Result<Value> {
    let (live, dead) = local_instance::snapshot_dcc_entries(&registry_dir)?;
    let mut payload = inventory(live, &registry_dir)?;
    payload["read_only"] = json!(true);
    payload["dead"] = Value::Array(dead.iter().map(local_instance::instance_summary).collect());
    Ok(payload)
}

fn inventory(entries: Vec<ServiceEntry>, registry_dir: &Path) -> anyhow::Result<Value> {
    let mut instances: Vec<_> = entries
        .into_iter()
        .map(local_instance::instance_to_value)
        .collect::<anyhow::Result<Vec<_>>>()?;
    instances.sort_by(|left, right| {
        let left_key = list_sort_key(left);
        let right_key = list_sort_key(right);
        left_key.cmp(&right_key)
    });

    Ok(json!({
        "total": instances.len(),
        "instances": instances,
        "source": "local_registry",
        "registry_dir": registry_dir,
        "gateway": {
            "current": {
                "name": "local",
                "role": "local",
                "registry_dir": registry_dir,
            },
            "candidates": [],
            "source": "local_registry"
        }
    }))
}

fn list_sort_key(value: &Value) -> (String, String) {
    let dcc = value
        .get("dcc_type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let id = value
        .get("instance_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    (dcc, id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshy_dcc_transport::discovery::file_registry::FileRegistry;
    use meshy_dcc_transport::discovery::types::{ServiceEntry, ServiceStatus};
    use std::time::{Duration, SystemTime};

    #[test]
    fn local_list_formats_registry_rows() {
        let dir = tempfile::tempdir().unwrap();
        let registry = FileRegistry::new(dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", 18080);
        entry.display_name = Some("Maya-Rig".to_string());
        entry.acquire_lease(
            "expired-workflow",
            Some("expired-job".to_string()),
            Some(SystemTime::now() - Duration::from_secs(1)),
        );
        registry.register(entry).unwrap();

        let payload = list_local_instances(dir.path().to_path_buf()).unwrap();

        assert_eq!(payload["source"], "local_registry");
        assert_eq!(payload["total"], 1);
        assert_eq!(payload["instances"][0]["dcc_type"], "maya");
        assert_eq!(
            payload["instances"][0]["mcp_url"],
            "http://127.0.0.1:18080/mcp"
        );
        assert_eq!(payload["instances"][0]["status"], "available");
        assert_eq!(payload["instances"][0]["lease_owner"], Value::Null);
        assert_eq!(payload["instances"][0]["current_job_id"], Value::Null);
        assert_eq!(payload["instances"][0]["lease_expires_at"], Value::Null);
        assert_eq!(
            payload["instances"][0]["direct_control"]["service_status"],
            ServiceStatus::Available.to_string()
        );
        assert!(payload.get("read_only").is_none());
    }

    /// Restores the directory permissions even when an assertion fails, so the
    /// temporary directory can be removed.
    #[cfg(unix)]
    struct ReadOnly(Vec<(std::path::PathBuf, u32)>);

    #[cfg(unix)]
    impl ReadOnly {
        fn apply(paths: &[(&std::path::Path, u32)]) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let mut restore = Vec::new();
            for (path, mode) in paths {
                let original = std::fs::metadata(path).unwrap().permissions().mode();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode)).unwrap();
                restore.push((path.to_path_buf(), original));
            }
            Self(restore)
        }
    }

    #[cfg(unix)]
    impl Drop for ReadOnly {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            for (path, mode) in self.0.iter().rev() {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_only_registry_lists_a_snapshot_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let registry = FileRegistry::new(dir.path()).unwrap();
        let mut live = ServiceEntry::new("maya", "127.0.0.1", 18080);
        live.pid = Some(std::process::id());
        registry.register(live).unwrap();
        let mut dead = ServiceEntry::new("blender", "127.0.0.1", 18081);
        dead.pid = Some(u32::MAX);
        let services = dir.path().join("services.json");
        let mut rows: Vec<ServiceEntry> =
            serde_json::from_str(&std::fs::read_to_string(&services).unwrap()).unwrap();
        rows.push(dead);
        let content = serde_json::to_string(&rows).unwrap();
        std::fs::write(&services, &content).unwrap();

        let _read_only = ReadOnly::apply(&[
            (&dir.path().join("services.lock"), 0o444),
            (dir.path(), 0o555),
        ]);
        if std::fs::File::create(dir.path().join("writable-probe")).is_ok() {
            // Permissions do not bind this user (root); nothing to test.
            return;
        }

        let payload = list_local_instances(dir.path().to_path_buf()).unwrap();

        assert_eq!(payload["read_only"], true);
        assert_eq!(payload["evicted"], 0);
        assert_eq!(payload["total"], 1);
        assert_eq!(payload["instances"][0]["dcc_type"], "maya");
        assert_eq!(payload["dead"][0]["dcc_type"], "blender");
        assert!(
            payload["read_only_reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty())
        );
        assert_eq!(std::fs::read_to_string(&services).unwrap(), content);
        drop(registry);
    }

    #[cfg(unix)]
    #[test]
    fn missing_registry_under_a_read_only_parent_lists_nothing() {
        let parent = tempfile::tempdir().unwrap();
        let registry_dir = parent.path().join("registry");
        let _read_only = ReadOnly::apply(&[(parent.path(), 0o555)]);
        if std::fs::create_dir(parent.path().join("writable-probe")).is_ok() {
            return;
        }

        let payload = list_local_instances(registry_dir.clone()).unwrap();

        assert_eq!(payload["read_only"], true);
        assert_eq!(payload["total"], 0);
        assert!(!registry_dir.exists());
    }

    #[test]
    fn unreadable_registry_still_reports_the_error() {
        let dir = tempfile::tempdir().unwrap();
        // Neither writable nor readable: the registry path is a file.
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, "not a directory").unwrap();

        assert!(list_local_instances(blocked).is_err());
    }
}
