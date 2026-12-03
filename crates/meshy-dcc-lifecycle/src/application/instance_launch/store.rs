//! Persisted lifecycle operation records for `start-instance`.
//!
//! The store backs two contracts: convergence (a second identical request must
//! converge on the already-owned instance instead of launching another host) and
//! the guarded stop operation (only the operation that launched a process may
//! stop it).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::domain::start_instance::{
    LIFECYCLE_DIR_NAME, LIFECYCLE_INDEX_FILE, LIFECYCLE_OPERATION_SCHEMA_VERSION,
    LifecycleOperation, unix_now_secs,
};

/// Holds one file per instance that accepted a stop, named by its id.
const STOPPING_DIR_NAME: &str = "stopping";
/// Serializes read-change-write cycles on operation records.
const RECORDS_LOCK_FILE: &str = ".records.lock";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct OperationIndex {
    /// `dcc_type|canonical-project` → owning operation id.
    #[serde(default)]
    operations: BTreeMap<String, String>,
}

/// Filesystem-backed store for lifecycle operation records.
#[derive(Debug, Clone)]
pub struct LifecycleStore {
    dir: PathBuf,
    /// Records of the transition registry
    /// ([`meshy_dcc_paths::transition_registry_dir`]), read when this store has
    /// no answer and never written: a record found there is saved here.
    fallback_dir: Option<PathBuf>,
}

impl LifecycleStore {
    pub fn new(registry_dir: &Path) -> Self {
        Self {
            dir: registry_dir.join(LIFECYCLE_DIR_NAME),
            fallback_dir: meshy_dcc_paths::transition_registry_dir(registry_dir)
                .map(|dir| dir.join(LIFECYCLE_DIR_NAME)),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Persist `operation` and bind it to its `dcc_type|project` key.
    pub fn save(&self, operation: &LifecycleOperation) -> anyhow::Result<()> {
        self.save_unbound(operation)?;

        // Configuration and stop receipts must not replace the original launch owner.
        if operation
            .management
            .as_ref()
            .is_some_and(|m| m.action != "start" || !operation.launched || !operation.owned)
        {
            return Ok(());
        }
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.dir.join(".index.lock"))?;
        lock.lock()?;

        let mut index = self.read_index()?;
        index.operations.insert(
            binding_key(&operation.dcc_type, &operation.project),
            operation.operation_id.clone(),
        );
        self.write_index(&index)?;
        Ok(())
    }

    /// Persist `operation` without touching the owning-operation index.
    ///
    /// A request that converges on an existing instance only observes it; it
    /// must not replace the operation that owns the launched process.
    pub fn save_unbound(&self, operation: &LifecycleOperation) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating lifecycle dir {}", self.dir.display()))?;
        let path = self.operation_path(&operation.operation_id);
        let encoded =
            serde_json::to_string_pretty(operation).context("encoding lifecycle operation")?;
        let mut staging = tempfile::NamedTempFile::new_in(&self.dir)?;
        std::io::Write::write_all(&mut staging, encoded.as_bytes())?;
        staging
            .persist(&path)
            .with_context(|| format!("writing lifecycle operation {}", path.display()))?;
        Ok(())
    }

    /// Change the stored record of `operation_id` in place.
    ///
    /// Two writers that each load, change and save the same record would drop
    /// one change, so `change` runs on the current record under a
    /// cross-process lock and the record is saved when it returns `true`,
    /// without changing the owner index. Returns whether it was saved; a
    /// missing record is left alone.
    pub fn modify(
        &self,
        operation_id: &str,
        change: impl FnOnce(&mut LifecycleOperation) -> anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating lifecycle dir {}", self.dir.display()))?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.dir.join(RECORDS_LOCK_FILE))?;
        lock.lock()?;
        let Some(mut operation) = self.load(operation_id)? else {
            return Ok(false);
        };
        if !change(&mut operation)? {
            return Ok(false);
        }
        // A change to an existing record never takes the owner binding: a
        // newer launch may own the project by now.
        self.save_unbound(&operation)?;
        Ok(true)
    }

    pub fn load(&self, operation_id: &str) -> anyhow::Result<Option<LifecycleOperation>> {
        let path = self.operation_path(operation_id);
        if path.is_file() {
            return Self::read_operation(&path, operation_id).map(Some);
        }
        match &self.fallback_dir {
            Some(dir) => {
                let path = dir.join(format!("{operation_id}.json"));
                if path.is_file() {
                    Self::read_operation(&path, operation_id).map(Some)
                } else {
                    Ok(None)
                }
            }
            None => Ok(None),
        }
    }

    fn read_operation(path: &Path, operation_id: &str) -> anyhow::Result<LifecycleOperation> {
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading lifecycle operation {}", path.display()))?;
        let operation: LifecycleOperation = serde_json::from_str(&raw)
            .with_context(|| format!("parsing lifecycle operation {}", path.display()))?;
        if operation.schema_version > LIFECYCLE_OPERATION_SCHEMA_VERSION {
            anyhow::bail!(
                "lifecycle operation {} uses schema_version {} newer than the supported {}",
                operation_id,
                operation.schema_version,
                LIFECYCLE_OPERATION_SCHEMA_VERSION
            );
        }
        Ok(operation)
    }

    /// Owning operation recorded for `dcc_type` + `project`, when it still
    /// points at a stored record. The transition registry's index is consulted
    /// only when this store binds no operation to the project.
    pub fn find_owned(
        &self,
        dcc_type: &str,
        project: &Path,
    ) -> anyhow::Result<Option<LifecycleOperation>> {
        if let Some(operation) = self.find_owned_in(&self.read_index()?, dcc_type, project)? {
            return Ok(Some(operation));
        }
        match &self.fallback_dir {
            Some(dir) => {
                let fallback = Self {
                    dir: dir.clone(),
                    fallback_dir: None,
                };
                let index = fallback.read_index()?;
                fallback.find_owned_in(&index, dcc_type, project)
            }
            None => Ok(None),
        }
    }

    fn find_owned_in(
        &self,
        index: &OperationIndex,
        dcc_type: &str,
        project: &Path,
    ) -> anyhow::Result<Option<LifecycleOperation>> {
        if let Some(operation_id) = index.operations.get(&binding_key(dcc_type, project)) {
            return self.load(operation_id);
        }
        // Records store the canonical project path, so a caller that passes a
        // non-canonical (or differently-prefixed) path still has to find its
        // operation: fall back to a path comparison instead of only key lookup.
        for operation_id in index.operations.values() {
            let Some(operation) = self.load(operation_id)? else {
                continue;
            };
            if operation.dcc_type.eq_ignore_ascii_case(dcc_type)
                && crate::application::instance_launch::same_path(&operation.project, project)
            {
                return Ok(Some(operation));
            }
        }
        Ok(None)
    }

    /// Record that `instance_id` accepted a stop. The host keeps its live row
    /// until it exits, so `start-instance` must wait it out, not reuse it.
    // ponytail: markers are never pruned (instance ids are never reused);
    // one small file per accepted stop, like the operation records here.
    pub fn mark_stopping(&self, instance_id: &uuid::Uuid) -> anyhow::Result<()> {
        let path = self.stopping_path(instance_id);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating stop marker dir {}", dir.display()))?;
        }
        std::fs::write(&path, unix_now_secs().to_string())
            .with_context(|| format!("writing stop marker {}", path.display()))
    }

    /// Also true for a stop an older CLI accepted in the transition registry.
    pub fn is_stopping(&self, instance_id: &uuid::Uuid) -> bool {
        self.stopping_path(instance_id).is_file()
            || self.fallback_dir.as_ref().is_some_and(|dir| {
                dir.join(STOPPING_DIR_NAME)
                    .join(instance_id.to_string())
                    .is_file()
            })
    }

    fn stopping_path(&self, instance_id: &uuid::Uuid) -> PathBuf {
        self.dir
            .join(STOPPING_DIR_NAME)
            .join(instance_id.to_string())
    }

    fn operation_path(&self, operation_id: &str) -> PathBuf {
        self.dir.join(format!("{operation_id}.json"))
    }

    fn index_path(&self) -> PathBuf {
        self.dir.join(LIFECYCLE_INDEX_FILE)
    }

    fn read_index(&self) -> anyhow::Result<OperationIndex> {
        let path = self.index_path();
        if !path.is_file() {
            return Ok(OperationIndex::default());
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading lifecycle index {}", path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("parsing lifecycle index {}", path.display()))
    }

    fn write_index(&self, index: &OperationIndex) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating lifecycle dir {}", self.dir.display()))?;
        let encoded = serde_json::to_string_pretty(index).context("encoding lifecycle index")?;
        // Readers do not take the index lock, so never expose a partial file.
        let mut staging = tempfile::NamedTempFile::new_in(&self.dir)?;
        std::io::Write::write_all(&mut staging, encoded.as_bytes())?;
        staging
            .persist(self.index_path())
            .with_context(|| format!("writing lifecycle index {}", self.index_path().display()))?;
        Ok(())
    }
}

/// Stable key binding one DCC type + project to one owning operation.
pub fn binding_key(dcc_type: &str, project: &Path) -> String {
    format!(
        "{}|{}",
        dcc_type.trim().to_ascii_lowercase(),
        project.display().to_string().to_ascii_lowercase()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn operation(id: &str, dcc_type: &str, project: &Path) -> LifecycleOperation {
        LifecycleOperation::new(
            id,
            dcc_type,
            project,
            Path::new("/opt/unity/Editor/Unity"),
            None,
        )
    }

    #[test]
    fn save_then_find_owned_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());
        let project = dir.path().join("MyProject");

        store.save(&operation("op-1", "unity", &project)).unwrap();

        let found = store.find_owned("unity", &project).unwrap().unwrap();
        assert_eq!(found.operation_id, "op-1");
        assert_eq!(found.dcc_type, "unity");
    }

    #[test]
    fn binding_is_case_insensitive_on_dcc_type() {
        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());
        let project = dir.path().join("MyProject");
        store.save(&operation("op-1", "Unity", &project)).unwrap();

        assert!(store.find_owned("unity", &project).unwrap().is_some());
    }

    #[test]
    fn different_projects_get_different_owners() {
        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());
        let first = dir.path().join("One");
        let second = dir.path().join("Two");
        store.save(&operation("op-1", "unity", &first)).unwrap();
        store.save(&operation("op-2", "unity", &second)).unwrap();

        assert_eq!(
            store
                .find_owned("unity", &first)
                .unwrap()
                .unwrap()
                .operation_id,
            "op-1"
        );
        assert_eq!(
            store
                .find_owned("unity", &second)
                .unwrap()
                .unwrap()
                .operation_id,
            "op-2"
        );
    }

    #[test]
    fn load_returns_none_for_unknown_operations() {
        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());

        assert!(store.load("missing").unwrap().is_none());
    }

    #[test]
    fn transition_records_are_read_when_missing_and_never_written() {
        let primary = tempfile::tempdir().unwrap();
        let legacy = tempfile::tempdir().unwrap();
        let legacy_records = legacy.path().join(LIFECYCLE_DIR_NAME);
        let older = LifecycleStore {
            dir: legacy_records.clone(),
            fallback_dir: None,
        };
        let project = primary.path().join("Scene");
        older
            .save(&operation("old-op", "blender", &project))
            .unwrap();
        let snapshot = |dir: &Path| {
            let mut files = Vec::new();
            let mut pending = vec![dir.to_path_buf()];
            while let Some(next) = pending.pop() {
                for entry in std::fs::read_dir(next).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        pending.push(path);
                    } else {
                        let bytes = std::fs::read(&path).unwrap();
                        files.push((path, bytes));
                    }
                }
            }
            files.sort();
            files
        };
        let legacy_before = snapshot(&legacy_records);

        let store = LifecycleStore {
            dir: primary.path().join(LIFECYCLE_DIR_NAME),
            fallback_dir: Some(legacy_records.clone()),
        };
        assert_eq!(
            store.load("old-op").unwrap().unwrap().operation_id,
            "old-op"
        );
        assert_eq!(
            store
                .find_owned("blender", &project)
                .unwrap()
                .unwrap()
                .operation_id,
            "old-op"
        );

        // A change to a transition record is saved in this store.
        assert!(
            store
                .modify("old-op", |operation| {
                    operation.pid = Some(4242);
                    Ok(true)
                })
                .unwrap()
        );
        assert_eq!(store.load("old-op").unwrap().unwrap().pid, Some(4242));
        assert!(store.dir().join("old-op.json").is_file());
        assert_eq!(snapshot(&legacy_records), legacy_before);

        // A stop an older CLI accepted there still counts.
        let stopped = uuid::Uuid::new_v4();
        assert!(!store.is_stopping(&stopped));
        older.mark_stopping(&stopped).unwrap();
        assert!(store.is_stopping(&stopped));
        let legacy_before = snapshot(&legacy_records);

        // This store's own binding wins over the transition registry.
        store
            .save(&operation("new-op", "blender", &project))
            .unwrap();
        assert_eq!(
            store
                .find_owned("blender", &project)
                .unwrap()
                .unwrap()
                .operation_id,
            "new-op"
        );
        assert_eq!(snapshot(&legacy_records), legacy_before);
    }
}
