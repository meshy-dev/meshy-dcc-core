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
        Ok(self
            .fallback_dir
            .as_deref()
            .and_then(|dir| Self::load_transition(dir, operation_id)))
    }

    /// A record of the transition registry. That registry belongs to an
    /// older CLI and is never cleaned up here, so an unreadable record, or one
    /// that is not private to this user, is skipped with a warning instead of
    /// failing the caller.
    fn load_transition(dir: &Path, operation_id: &str) -> Option<LifecycleOperation> {
        let path = dir.join(format!("{operation_id}.json"));
        let raw = read_transition_file(dir, &path)?;
        Self::parse_operation(&raw, &path, operation_id)
            .inspect_err(|error| {
                tracing::warn!("skipping transition registry record: {error:#}");
            })
            .ok()
    }

    fn read_operation(path: &Path, operation_id: &str) -> anyhow::Result<LifecycleOperation> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading lifecycle operation {}", path.display()))?;
        Self::parse_operation(&raw, path, operation_id)
    }

    fn parse_operation(
        raw: &str,
        path: &Path,
        operation_id: &str,
    ) -> anyhow::Result<LifecycleOperation> {
        let operation: LifecycleOperation = serde_json::from_str(raw)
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
    /// only when this store binds no operation to the project; unreadable
    /// records there are skipped (see [`Self::load_transition`]).
    pub fn find_owned(
        &self,
        dcc_type: &str,
        project: &Path,
    ) -> anyhow::Result<Option<LifecycleOperation>> {
        let index = read_index_at(&self.index_path())?;
        if let Some(operation) = Self::find_owned_in(&index, dcc_type, project, |id| self.load(id))?
        {
            return Ok(Some(operation));
        }
        let Some(dir) = &self.fallback_dir else {
            return Ok(None);
        };
        let index_path = dir.join(LIFECYCLE_INDEX_FILE);
        let Some(raw) = read_transition_file(dir, &index_path) else {
            return Ok(None);
        };
        let index = match parse_index(&raw, &index_path) {
            Ok(index) => index,
            Err(error) => {
                tracing::warn!("skipping transition registry index: {error:#}");
                return Ok(None);
            }
        };
        // This store's copy of a record wins: a late registration may have
        // added the instance id to it.
        Self::find_owned_in(&index, dcc_type, project, |id| self.load(id))
    }

    fn find_owned_in(
        index: &OperationIndex,
        dcc_type: &str,
        project: &Path,
        load: impl Fn(&str) -> anyhow::Result<Option<LifecycleOperation>>,
    ) -> anyhow::Result<Option<LifecycleOperation>> {
        if let Some(operation_id) = index.operations.get(&binding_key(dcc_type, project)) {
            return load(operation_id);
        }
        // Records store the canonical project path, so a caller that passes a
        // non-canonical (or differently-prefixed) path still has to find its
        // operation: fall back to a path comparison instead of only key lookup.
        for operation_id in index.operations.values() {
            let Some(operation) = load(operation_id)? else {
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
                read_transition_file(
                    dir,
                    &dir.join(STOPPING_DIR_NAME).join(instance_id.to_string()),
                )
                .is_some()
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
        read_index_at(&self.index_path())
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

/// The content of `path`, under the transition registry's lifecycle `dir`,
/// read through handles checked to be private to this user from the registry
/// down ([`meshy_dcc_paths::read_transition_file`]). `None` when it is
/// missing, or with a warning when it may not or cannot be read.
fn read_transition_file(dir: &Path, path: &Path) -> Option<String> {
    let registry = dir.parent().unwrap_or(dir);
    match meshy_dcc_paths::read_transition_file(registry, path) {
        Ok(raw) => Some(raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(
                "skipping {} of the previous registry: {error}",
                path.display()
            );
            None
        }
    }
}

fn read_index_at(path: &Path) -> anyhow::Result<OperationIndex> {
    if !path.is_file() {
        return Ok(OperationIndex::default());
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading lifecycle index {}", path.display()))?;
    parse_index(&raw, path)
}

fn parse_index(raw: &str, path: &Path) -> anyhow::Result<OperationIndex> {
    serde_json::from_str(raw).with_context(|| format!("parsing lifecycle index {}", path.display()))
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

    /// The transition registry's index binds the project, and a late
    /// registration added the instance id to the record saved here: the
    /// binding resolves to that record, not to the older copy without an id.
    #[test]
    fn transition_bindings_resolve_to_the_record_saved_here() {
        let primary = tempfile::tempdir().unwrap();
        let legacy = tempfile::tempdir().unwrap();
        let legacy_records = legacy.path().join(LIFECYCLE_DIR_NAME);
        let project = primary.path().join("Scene");
        LifecycleStore {
            dir: legacy_records.clone(),
            fallback_dir: None,
        }
        .save(&operation("old-op", "unity", &project))
        .unwrap();
        let store = LifecycleStore {
            dir: primary.path().join(LIFECYCLE_DIR_NAME),
            fallback_dir: Some(legacy_records),
        };
        let instance_id = uuid::Uuid::new_v4().to_string();
        assert!(
            store
                .modify("old-op", |operation| {
                    operation.instance_id = Some(instance_id.clone());
                    Ok(true)
                })
                .unwrap()
        );

        let loaded = store.load("old-op").unwrap().unwrap();
        let owned = store.find_owned("unity", &project).unwrap().unwrap();
        assert_eq!(loaded.instance_id.as_deref(), Some(instance_id.as_str()));
        assert_eq!(owned.instance_id, loaded.instance_id);
    }

    /// Unreadable records an older CLI left in the transition registry are
    /// skipped, so they never block a start; this store's own stay errors.
    #[test]
    fn unreadable_transition_records_are_skipped() {
        let mut newer =
            serde_json::to_value(operation("old-op", "blender", Path::new("/projects/Old")))
                .unwrap();
        newer["schema_version"] = 99.into();
        let newer = newer.to_string();
        let index = r#"{"operations":{"blender|/projects/old":"old-op"}}"#;
        for (label, index, record) in [
            ("index", "{not json", None),
            ("record", index, Some("{not json")),
            ("schema", index, Some(newer.as_str())),
        ] {
            let primary = tempfile::tempdir().unwrap();
            let legacy = tempfile::tempdir().unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(
                legacy.path(),
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            )
            .unwrap();
            let legacy_records = legacy.path().join(LIFECYCLE_DIR_NAME);
            std::fs::create_dir(&legacy_records).unwrap();
            let index_path = legacy_records.join(LIFECYCLE_INDEX_FILE);
            std::fs::write(&index_path, index).unwrap();
            assert_eq!(
                read_transition_file(&legacy_records, &index_path).as_deref(),
                Some(index)
            );
            if let Some(record) = record {
                let record_path = legacy_records.join("old-op.json");
                std::fs::write(&record_path, record).unwrap();
                assert_eq!(
                    read_transition_file(&legacy_records, &record_path).as_deref(),
                    Some(record)
                );
            }
            let store = LifecycleStore {
                dir: primary.path().join(LIFECYCLE_DIR_NAME),
                fallback_dir: Some(legacy_records),
            };

            for project in ["/projects/New", "/projects/Old"] {
                assert!(
                    store
                        .find_owned("blender", Path::new(project))
                        .unwrap_or_else(|error| panic!("{label}: {error:#}"))
                        .is_none(),
                    "{label}"
                );
            }
            assert!(store.load("old-op").unwrap().is_none(), "{label}");

            std::fs::create_dir_all(store.dir()).unwrap();
            std::fs::write(store.dir().join(LIFECYCLE_INDEX_FILE), "{not json").unwrap();
            assert!(
                store
                    .find_owned("blender", Path::new("/projects/New"))
                    .is_err(),
                "{label}"
            );
        }
    }
}
