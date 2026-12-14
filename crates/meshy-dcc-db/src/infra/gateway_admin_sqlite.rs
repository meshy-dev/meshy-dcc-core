//! Gateway admin SQLite reader + writer thread (traces, audits, custom skill paths).
//!
//! JSON blobs for traces/audits are opaque at this layer; the gateway deserialises
//! into its own trace/audit types.

use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, ToSql, params, params_from_iter};
use serde::Deserialize;
use serde_json::json;

use crate::domain::error::DbError;
use crate::domain::feedback_finding::{FeedbackFindingInsert, FeedbackFindingRow};
use crate::domain::gateway_admin_audit::GatewayAdminAuditPersistedJson;
use crate::domain::gateway_admin_deregistered::GatewayDeregisteredInstanceJson;
use crate::domain::script_promotion::ScriptPromotionBumpJson;
use crate::infra::feedback_finding_sqlite as finding;
use crate::infra::feedback_report_sqlite::{
    insert_feedback_report, list_feedback_reports_json, prune_feedback_reports,
};
use crate::infra::gateway_admin_ro_pool::{FileIdentity, ReadOnlyPool, current_file_identity};
use crate::infra::gateway_admin_schema::GATEWAY_ADMIN_SQLITE_DDL;
use crate::infra::gateway_admin_session_sqlite as session;
use crate::infra::script_promotion_sqlite::{
    bump_script_promotion_counter, get_script_promotion_counter_json,
    list_script_promotion_counters_json,
};

const SCHEMA: &str = GATEWAY_ADMIN_SQLITE_DDL;
const WRITER_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
struct TraceInsertMeta {
    request_id: String,
    started_at: u64,
}

#[derive(Clone)]
pub struct GatewayAdminSqliteReader {
    pool: Arc<ReadOnlyPool>,
}

impl GatewayAdminSqliteReader {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            pool: Arc::new(ReadOnlyPool::new(path)),
        }
    }

    fn path(&self) -> &Path {
        self.pool.path()
    }

    /// Raw `trace_json` rows, newest first, bounded by `limit`.
    pub fn list_traces_since_json(&self, cutoff: Option<SystemTime>, limit: usize) -> Vec<String> {
        let cutoff_ms = cutoff
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        self.pool
            .with_conn(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT trace_json FROM traces WHERE started_ms >= ?1 ORDER BY started_ms DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![cutoff_ms, limit as i64], |row| {
                    let s: String = row.get(0)?;
                    Ok(s)
                })?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default()
    }

    pub fn get_trace_json(&self, request_id: &str) -> Option<String> {
        self.pool
            .with_conn(|conn| {
                let mut stmt =
                    conn.prepare_cached("SELECT trace_json FROM traces WHERE request_id = ?1")?;
                stmt.query_row(params![request_id], |row| row.get(0))
                    .optional()
            })
            .flatten()
    }

    pub fn list_audits_recent_json(&self, limit: usize) -> Vec<String> {
        self.pool
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT audit_json FROM audits ORDER BY ts_ms DESC LIMIT ?1")?;
                let rows = stmt.query_map(params![limit as i64], |row| {
                    let s: String = row.get(0)?;
                    Ok(s)
                })?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default()
    }

    /// Raw `audit_json` rows with `ts_ms >= cutoff_ms`, newest first, bounded by `limit`.
    pub fn list_audits_since_json(&self, cutoff: Option<SystemTime>, limit: usize) -> Vec<String> {
        let cutoff_ms = cutoff
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        self.pool
            .with_conn(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT audit_json FROM audits WHERE ts_ms >= ?1 ORDER BY ts_ms DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![cutoff_ms, limit as i64], |row| {
                    let s: String = row.get(0)?;
                    Ok(s)
                })?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default()
    }

    pub fn list_custom_skill_paths(&self) -> Vec<(i64, String)> {
        self.pool
            .with_conn(|conn| {
                let mut stmt =
                    conn.prepare_cached("SELECT id, path FROM skill_paths_custom ORDER BY id ASC")?;
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default()
    }

    pub fn list_deregistered_instances_json(&self, limit: usize) -> Vec<String> {
        self.pool
            .with_conn(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT entry_json FROM deregistered_instances ORDER BY ts_ms DESC, id DESC LIMIT ?1",
                )?;
                let rows = stmt.query_map(params![limit as i64], |row| {
                    let s: String = row.get(0)?;
                    Ok(s)
                })?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default()
    }

    /// PIP-2751: List sessions, newest first, with optional filters.
    pub fn list_sessions_json(
        &self,
        limit: usize,
        dcc_type: Option<&str>,
        status: Option<&str>,
    ) -> Vec<String> {
        self.pool
            .with_conn(|conn| session::list_sessions_json(conn, limit, dcc_type, status))
            .unwrap_or_default()
    }

    /// PIP-2751: Get a single session by id.
    pub fn get_session_json(&self, session_id: &str) -> Option<String> {
        self.pool
            .with_conn(|conn| session::get_session_json(conn, session_id))
            .flatten()
    }

    /// PIP-2751: List session events for a given session, newest first.
    pub fn list_session_events_json(&self, session_id: &str, limit: usize) -> Vec<String> {
        self.pool
            .with_conn(|conn| session::list_session_events_json(conn, session_id, limit))
            .unwrap_or_default()
    }

    /// Read one recording's ordered projection from the shared session timeline.
    pub fn list_recording_events_json(
        &self,
        session_id: &str,
        recording_id: &str,
        limit: usize,
    ) -> Vec<String> {
        self.pool
            .with_conn(|conn| {
                session::list_recording_events_json(conn, session_id, recording_id, limit)
            })
            .unwrap_or_default()
    }

    /// Return recording starts whose latest lifecycle event is still `started`.
    pub fn list_unfinished_recording_starts_json(&self, limit: usize) -> Vec<String> {
        self.pool
            .with_conn(|conn| session::list_unfinished_recording_starts_json(conn, limit))
            .unwrap_or_default()
    }

    /// List experiment definitions from the existing session event timeline.
    pub fn list_experiments_json(&self, limit: usize) -> Vec<String> {
        self.pool
            .with_conn(|conn| session::list_experiments_json(conn, limit))
            .unwrap_or_default()
    }

    /// Project all events for one experiment from the shared session timeline.
    pub fn list_experiment_events_json(&self, experiment_id: &str, limit: usize) -> Vec<String> {
        self.pool
            .with_conn(|conn| session::list_experiment_events_json(conn, experiment_id, limit))
            .unwrap_or_default()
    }

    /// PIP-2751: List tool calls for a given session, newest first.
    pub fn list_tool_calls_json(&self, session_id: &str, limit: usize) -> Vec<String> {
        self.pool
            .with_conn(|conn| session::list_tool_calls_json(conn, session_id, limit))
            .unwrap_or_default()
    }

    /// PIP-2751: List all tool calls, newest first, with optional session filter.
    pub fn list_all_tool_calls_json(&self, limit: usize, session_id: Option<&str>) -> Vec<String> {
        self.pool
            .with_conn(|conn| session::list_all_tool_calls_json(conn, limit, session_id))
            .unwrap_or_default()
    }

    /// Look up one report by its `(repo, fingerprint)` dedup key.
    pub fn get_feedback_finding(
        &self,
        repo: &str,
        fingerprint: &str,
    ) -> Option<FeedbackFindingRow> {
        self.pool
            .with_conn(|conn| finding::select_feedback_finding_opt(conn, repo, fingerprint))
            .flatten()
    }

    /// Most recently seen reports, newest first, bounded by `limit`.
    pub fn list_feedback_findings(&self, limit: usize) -> Vec<FeedbackFindingRow> {
        self.pool
            .with_conn(|conn| finding::list_feedback_findings(conn, limit))
            .unwrap_or_default()
    }

    pub fn list_agent_memory_json(
        &self,
        layer: Option<&str>,
        dcc_name: Option<&str>,
        session_id: Option<&str>,
        key_prefix: Option<&str>,
        limit: usize,
    ) -> Vec<String> {
        let mut sql = String::from(
            "SELECT id, layer, key, session_id, dcc_name, score, created_unix_secs, payload_json \
             FROM agent_memory WHERE 1 = 1",
        );
        let mut values: Vec<Box<dyn ToSql>> = Vec::new();
        if let Some(value) = non_empty(layer) {
            sql.push_str(" AND layer = ?");
            values.push(Box::new(value.to_owned()));
        }
        if let Some(value) = non_empty(dcc_name) {
            sql.push_str(" AND dcc_name = ?");
            values.push(Box::new(value.to_owned()));
        }
        if let Some(value) = non_empty(session_id) {
            sql.push_str(" AND session_id = ?");
            values.push(Box::new(value.to_owned()));
        }
        if let Some(value) = non_empty(key_prefix) {
            sql.push_str(r" AND key LIKE ? ESCAPE '\'");
            values.push(Box::new(sqlite_like_prefix(value)));
        }
        sql.push_str(" ORDER BY created_unix_secs DESC, score DESC, id DESC LIMIT ?");
        values.push(Box::new(limit.clamp(1, 1_000) as i64));
        self.pool
            .with_conn(|conn| {
                let refs: Vec<&dyn ToSql> = values.iter().map(|value| value.as_ref()).collect();
                let mut stmt = conn.prepare_cached(&sql)?;
                let rows = stmt.query_map(params_from_iter(refs), |row| {
                    let payload_json: String = row.get(7)?;
                    let payload = serde_json::from_str::<serde_json::Value>(&payload_json)
                        .unwrap_or_default();
                    Ok(json!({
                        "id": row.get::<_, i64>(0)?,
                        "layer": row.get::<_, String>(1)?,
                        "key": row.get::<_, String>(2)?,
                        "session_id": row.get::<_, String>(3)?,
                        "dcc_name": row.get::<_, String>(4)?,
                        "score": row.get::<_, f64>(5)?,
                        "created_unix_secs": row.get::<_, f64>(6)?,
                        "payload": payload,
                    })
                    .to_string())
                })?;
                Ok(rows.filter_map(|row| row.ok()).collect())
            })
            .unwrap_or_default()
    }

    /// #2297-A3: Read one persisted repeat counter as JSON.
    #[must_use]
    pub fn get_script_promotion_counter_json(
        &self,
        sha256: &str,
        dcc_type: &str,
        tool_name: &str,
    ) -> Option<String> {
        self.pool
            .with_conn(|conn| get_script_promotion_counter_json(conn, sha256, dcc_type, tool_name))
            .flatten()
    }

    /// #2297-A3: Read repeat counters as JSON, most recently bumped first.
    #[must_use]
    pub fn list_script_promotion_counters_json(&self, limit: usize) -> Vec<String> {
        self.pool
            .with_conn(|conn| list_script_promotion_counters_json(conn, limit))
            .unwrap_or_default()
    }
    /// Raw `report_json` rows for persisted feedback, newest first, bounded by `limit`.
    ///
    /// `cutoff_ms` filters on `occurred_at_ms`; `dcc` / `severity` are
    /// case-insensitive equality filters, matching the JSONL fallback path.
    /// See [`crate::infra::feedback_report_sqlite`] for the SQL.
    #[must_use]
    pub fn list_feedback_reports_json(
        &self,
        cutoff_ms: Option<i64>,
        dcc: Option<&str>,
        severity: Option<&str>,
        limit: usize,
    ) -> Vec<String> {
        self.pool
            .with_conn(|conn| list_feedback_reports_json(conn, cutoff_ms, dcc, severity, limit))
            .unwrap_or_default()
    }
}

/// Longest [`GatewayAdminSqliteLane::flush`] waits for the writer to catch up.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// A lane logs a flush timeout at most once per this interval.
const FLUSH_WARN_INTERVAL: Duration = Duration::from_secs(60);

/// Writes that can wait for the writer thread before new ones are dropped.
const QUEUE_CAPACITY: usize = 8_192;

enum PersistMsg {
    TraceJson(String),
    AuditJson(String),
    DeregisteredInstanceJson(String),
    AddSkillPath(String),
    DeleteSkillPath(i64),
    DeleteAgentMemory {
        id: Option<i64>,
        layer: Option<String>,
        dcc_name: Option<String>,
        session_id: Option<String>,
        key_prefix: Option<String>,
    },
    /// PIP-2751: Structured tool-call event (JSON-serialized ToolCallEvent).
    ToolCallEventJson(String),
    /// PIP-2751: Session upsert (JSON-serialized Session).
    SessionUpsertJson(String),
    /// PIP-2751: Session lifecycle event (JSON-serialized).
    SessionEventJson(String),
    /// #2253-E1: Agent feedback report (JSON-serialized).
    FeedbackReportJson(String),
    /// #2297-A3: Repeat-counter bump (JSON-serialized ScriptPromotionBumpJson).
    ScriptPromotionBumpJson(String),
}

/// The sending side of the write queue. `accepted` counts the messages the
/// queue took; it changes only under this mutex, together with the send, so
/// message `n` in queue order is accepted write number `n`.
struct WriteQueue {
    tx: Option<SyncSender<PersistMsg>>,
    accepted: u64,
}

#[derive(Default)]
struct WriteProgressState {
    /// Messages the writer thread has handled (written, or dropped after an
    /// error), in queue order.
    applied: u64,
    /// The writer thread has exited; `applied` will not move again.
    stopped: bool,
    /// Messages the writer thread has taken off the queue.
    #[cfg(test)]
    taken: u64,
}

/// How far the writer thread has got, for [`GatewayAdminSqliteLane::flush`]
/// to wait on without putting anything in the write queue.
#[derive(Default)]
struct WriteProgress {
    state: Mutex<WriteProgressState>,
    changed: Condvar,
}

enum CatchUp {
    Reached,
    TimedOut { pending: u64 },
    Stopped,
}

impl WriteProgress {
    fn advance(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.applied += 1;
        }
        self.changed.notify_all();
    }

    #[cfg(test)]
    fn take(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.taken += 1;
        }
        self.changed.notify_all();
    }

    fn stop(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.stopped = true;
        }
        self.changed.notify_all();
    }

    /// Wait until the writer has handled `target` messages.
    fn wait_for(&self, target: u64, timeout: Duration) -> CatchUp {
        let Ok(state) = self.state.lock() else {
            return CatchUp::Stopped;
        };
        let Ok((state, _)) = self.changed.wait_timeout_while(state, timeout, |state| {
            state.applied < target && !state.stopped
        }) else {
            return CatchUp::Stopped;
        };
        if state.stopped {
            CatchUp::Stopped
        } else if state.applied >= target {
            CatchUp::Reached
        } else {
            CatchUp::TimedOut {
                pending: target - state.applied,
            }
        }
    }
}

/// Marks the writer stopped however its thread ends, panics included.
struct StopOnExit(Arc<WriteProgress>);

impl Drop for StopOnExit {
    fn drop(&mut self) {
        self.0.stop();
    }
}

struct SyncWriterState {
    conn: Option<Connection>,
    /// File identity of the database `conn` (or the initial schema bootstrap)
    /// targeted. If the path switches to a different inode/file, the writer
    /// reopens and ensures the schema on the new database before writing.
    file_id: Option<FileIdentity>,
}

struct LaneShared {
    reader: GatewayAdminSqliteReader,
    queue: Mutex<WriteQueue>,
    progress: Arc<WriteProgress>,
    join: Mutex<Option<JoinHandle<()>>>,
    last_flush_warning: Mutex<Option<Instant>>,
    /// Ensures `SCHEMA` DDL executes once at DB initialization rather than on
    /// every synchronous write.
    schema_initialized: AtomicBool,
    /// Persistent write connection reused by synchronous upserts (e.g.
    /// `upsert_feedback_finding`), tracked by file identity to follow path or
    /// symlink switches without writing to a replaced database.
    sync_writer: Mutex<SyncWriterState>,
    #[cfg(test)]
    ddl_runs: AtomicUsize,
}

impl Drop for LaneShared {
    fn drop(&mut self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.tx.take();
        }
        if let Ok(mut jg) = self.join.lock()
            && let Some(j) = jg.take()
        {
            let _ = j.join();
        }
    }
}

#[derive(Clone)]
pub struct GatewayAdminSqliteLane {
    inner: Arc<LaneShared>,
}

impl GatewayAdminSqliteLane {
    pub fn spawn(path: PathBuf, retention_days: u32) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        {
            let conn = Connection::open(&path).map_err(|e| e.to_string())?;
            let _ = conn.busy_timeout(WRITER_BUSY_TIMEOUT);
            conn.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
        }
        let init_file_id = current_file_identity(&path);

        let (tx, rx) = sync_channel::<PersistMsg>(QUEUE_CAPACITY);
        let progress = Arc::new(WriteProgress::default());
        let path_thread = path.clone();
        let progress_thread = StopOnExit(progress.clone());
        let join = std::thread::Builder::new()
            .name("meshy-dcc-admin-sqlite".into())
            .spawn(move || {
                writer_main(path_thread, retention_days, rx, &progress_thread.0);
                drop(progress_thread);
            })
            .map_err(|e| e.to_string())?;

        Ok(Self {
            inner: Arc::new(LaneShared {
                reader: GatewayAdminSqliteReader::new(path),
                queue: Mutex::new(WriteQueue {
                    tx: Some(tx),
                    accepted: 0,
                }),
                progress,
                join: Mutex::new(Some(join)),
                last_flush_warning: Mutex::new(None),
                schema_initialized: AtomicBool::new(true),
                sync_writer: Mutex::new(SyncWriterState {
                    conn: None,
                    file_id: init_file_id,
                }),
                #[cfg(test)]
                ddl_runs: AtomicUsize::new(1),
            }),
        })
    }

    #[must_use]
    pub fn reader(&self) -> GatewayAdminSqliteReader {
        self.inner.reader.clone()
    }

    pub fn try_persist_trace_json(&self, trace_json: &str) {
        let _ = self.enqueue(PersistMsg::TraceJson(trace_json.to_owned()));
    }

    /// Queue `msg` for the writer thread without blocking; `false` when the
    /// queue is full or the writer is gone and the write was dropped.
    fn enqueue(&self, msg: PersistMsg) -> bool {
        let Ok(mut queue) = self.inner.queue.lock() else {
            return false;
        };
        let accepted = queue.tx.as_ref().is_some_and(|tx| tx.try_send(msg).is_ok());
        if accepted {
            queue.accepted += 1;
        }
        accepted
    }

    /// Block until the writer thread has handled every write queued before
    /// this call: written it, or dropped it after a database error.
    ///
    /// The `try_persist_*` helpers are fire-and-forget, so a read that must
    /// see a row the caller just queued calls this first. It puts nothing in
    /// the write queue, so a waiting read never takes room from a write.
    /// Returns `false` when the writer thread is gone, or when it has not
    /// caught up within five seconds (for example while the database is
    /// locked); the caller then reads whatever is already on disk. A timeout
    /// is logged as a warning, at most once a minute.
    #[must_use]
    pub fn flush(&self) -> bool {
        let target = match self.inner.queue.lock() {
            Ok(queue) if queue.tx.is_some() => queue.accepted,
            _ => return false,
        };
        match self.inner.progress.wait_for(target, FLUSH_TIMEOUT) {
            CatchUp::Reached => true,
            CatchUp::TimedOut { pending } => {
                self.warn_flush_timeout(pending);
                false
            }
            CatchUp::Stopped => false,
        }
    }

    fn warn_flush_timeout(&self, pending: u64) {
        let now = Instant::now();
        if let Ok(mut last) = self.inner.last_flush_warning.lock() {
            if last.is_some_and(|at| now.duration_since(at) < FLUSH_WARN_INTERVAL) {
                return;
            }
            *last = Some(now);
        }
        tracing::warn!(
            timeout_secs = FLUSH_TIMEOUT.as_secs(),
            pending,
            "admin sqlite: flush timed out; reading the rows already on disk, recent writes may be missing"
        );
    }

    pub fn try_persist_audit_json(&self, audit_json: &str) {
        let _ = self.enqueue(PersistMsg::AuditJson(audit_json.to_owned()));
    }

    pub fn try_persist_deregistered_instance_json(&self, json: &str) {
        let _ = self.enqueue(PersistMsg::DeregisteredInstanceJson(json.to_owned()));
    }

    pub fn try_add_skill_path(&self, path: String) -> bool {
        self.enqueue(PersistMsg::AddSkillPath(path))
    }

    pub fn try_delete_skill_path(&self, id: i64) -> bool {
        self.enqueue(PersistMsg::DeleteSkillPath(id))
    }

    pub fn try_delete_agent_memory(
        &self,
        id: Option<i64>,
        layer: Option<String>,
        dcc_name: Option<String>,
        session_id: Option<String>,
        key_prefix: Option<String>,
    ) -> bool {
        self.enqueue(PersistMsg::DeleteAgentMemory {
            id,
            layer,
            dcc_name,
            session_id,
            key_prefix,
        })
    }

    /// PIP-2751: Persist a structured tool-call event.
    pub fn try_persist_tool_call_event_json(&self, json: &str) {
        let _ = self.enqueue(PersistMsg::ToolCallEventJson(json.to_owned()));
    }

    /// PIP-2751: Upsert a session record.
    pub fn try_upsert_session_json(&self, json: &str) {
        let _ = self.enqueue(PersistMsg::SessionUpsertJson(json.to_owned()));
    }

    /// PIP-2751: Persist a session lifecycle event.
    pub fn try_persist_session_event_json(&self, json: &str) {
        let _ = self.enqueue(PersistMsg::SessionEventJson(json.to_owned()));
    }

    /// #2253-E1: Persist an agent feedback report.
    pub fn try_persist_feedback_report_json(&self, json: &str) {
        let _ = self.enqueue(PersistMsg::FeedbackReportJson(json.to_owned()));
    }

    /// #2297-A3: Record one repeat observation of a materialised script.
    ///
    /// Fire-and-forget: the bump is applied by the writer thread, so the
    /// caller must not block on the resulting count.
    pub fn try_bump_script_promotion_counter_json(&self, json: &str) {
        let _ = self.enqueue(PersistMsg::ScriptPromotionBumpJson(json.to_owned()));
    }

    /// Insert or collapse one feedback report and return the resulting row.
    ///
    /// Unlike the `try_persist_*` helpers this is **synchronous**: the gateway
    /// needs `occurrence_count` and the row id to build its HTTP response, and
    /// reading them back over the async lane would race the writer thread.
    /// Reuses a dedicated WAL writer connection and relies on the one-time DDL
    /// run at lane initialization instead of re-executing `SCHEMA` per call.
    pub fn upsert_feedback_finding(
        &self,
        row: &FeedbackFindingInsert,
    ) -> Result<FeedbackFindingRow, DbError> {
        let path = self.path();
        let mut guard = self
            .inner
            .sync_writer
            .lock()
            .map_err(|_| DbError::Backend("sync writer lock poisoned".to_string()))?;
        let current_id = current_file_identity(path);
        let file_changed = current_id.is_none() || guard.file_id != current_id;
        if file_changed {
            guard.conn = None;
        }
        let need_ddl = file_changed || !self.inner.schema_initialized.load(Ordering::Acquire);
        if guard.conn.is_none() {
            let conn = open_sync_writer(path)?;
            if need_ddl {
                self.run_schema_ddl(&conn)?;
            }
            guard.file_id = current_file_identity(path);
            guard.conn = Some(conn);
        }
        let conn = guard.conn.as_mut().expect("sync writer initialized");
        match finding::upsert_feedback_finding(conn, row) {
            Ok(persisted) => Ok(persisted),
            Err(_) => {
                // Drop a potentially stale connection (e.g. replaced DB file),
                // ensure schema once on the replacement, and retry once.
                guard.conn = None;
                let mut fresh = open_sync_writer(path)?;
                self.run_schema_ddl(&fresh)?;
                let persisted = finding::upsert_feedback_finding(&mut fresh, row)?;
                guard.file_id = current_file_identity(path);
                guard.conn = Some(fresh);
                Ok(persisted)
            }
        }
    }

    fn run_schema_ddl(&self, conn: &Connection) -> Result<(), DbError> {
        conn.execute_batch(SCHEMA)
            .map_err(|error| DbError::Backend(error.to_string()))?;
        self.inner.schema_initialized.store(true, Ordering::Release);
        #[cfg(test)]
        self.inner.ddl_runs.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Filesystem path of the admin SQLite database.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.inner.reader.path()
    }

    /// Look up one report by its dedup key without writing.
    #[must_use]
    pub fn get_feedback_finding(
        &self,
        repo: &str,
        fingerprint: &str,
    ) -> Option<FeedbackFindingRow> {
        self.inner.reader.get_feedback_finding(repo, fingerprint)
    }

    /// Most recently seen reports, newest first, bounded by `limit`.
    #[must_use]
    pub fn list_feedback_findings(&self, limit: usize) -> Vec<FeedbackFindingRow> {
        self.inner.reader.list_feedback_findings(limit)
    }
}

fn open_sync_writer(path: &Path) -> Result<Connection, DbError> {
    let conn = Connection::open(path).map_err(|error| DbError::Backend(error.to_string()))?;
    let _ = conn.busy_timeout(WRITER_BUSY_TIMEOUT);
    conn.execute_batch("PRAGMA synchronous=NORMAL;")
        .map_err(|error| DbError::Backend(error.to_string()))?;
    Ok(conn)
}

fn writer_main(
    path: PathBuf,
    retention_days: u32,
    rx: Receiver<PersistMsg>,
    progress: &WriteProgress,
) {
    let Ok(mut conn) = Connection::open(&path) else {
        tracing::error!(path = %path.display(), "admin sqlite writer: failed to open DB");
        return;
    };
    let _ = conn.busy_timeout(WRITER_BUSY_TIMEOUT);
    let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");
    let mut n: u64 = 0;
    while let Ok(msg) = rx.recv() {
        #[cfg(test)]
        progress.take();
        match msg {
            PersistMsg::TraceJson(json) => {
                if let Ok(meta) = serde_json::from_str::<TraceInsertMeta>(&json) {
                    let ms = meta.started_at.min(i64::MAX as u64) as i64;
                    if let Err(e) = conn.execute(
                        "INSERT OR REPLACE INTO traces (request_id, started_ms, trace_json) VALUES (?1, ?2, ?3)",
                        params![meta.request_id, ms, json],
                    ) {
                        tracing::debug!(error = %e, request_id = %meta.request_id, "admin sqlite: trace insert failed");
                    }
                }
            }
            PersistMsg::AuditJson(json) => {
                if let Ok(p) = serde_json::from_str::<GatewayAdminAuditPersistedJson>(&json)
                    && let Err(e) = conn.execute(
                        "INSERT OR REPLACE INTO audits (request_id, ts_ms, audit_json) VALUES (?1, ?2, ?3)",
                        params![p.request_id, p.timestamp_ms as i64, json],
                    )
                {
                    tracing::debug!(error = %e, request_id = %p.request_id, "admin sqlite: audit insert failed");
                }
            }
            PersistMsg::DeregisteredInstanceJson(json) => {
                if let Ok(p) = serde_json::from_str::<GatewayDeregisteredInstanceJson>(&json) {
                    if let Err(e) = conn.execute(
                        "INSERT INTO deregistered_instances (ts_ms, dcc_type, instance_id, reason, entry_json) VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            p.timestamp_ms.min(i64::MAX as u64) as i64,
                            p.dcc_type,
                            p.instance_id,
                            p.reason,
                            json,
                        ],
                    ) {
                        tracing::debug!(error = %e, "admin sqlite: deregistered instance insert failed");
                    } else {
                        prune_deregistered_instances(&mut conn, 100);
                    }
                }
            }
            PersistMsg::AddSkillPath(p) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                if let Err(e) = conn.execute(
                    "INSERT OR IGNORE INTO skill_paths_custom (path, created_ms) VALUES (?1, ?2)",
                    params![p, now],
                ) {
                    tracing::debug!(error = %e, path = %p, "admin sqlite: skill path insert failed");
                }
            }
            PersistMsg::DeleteSkillPath(id) => {
                if let Err(e) = conn.execute("DELETE FROM skill_paths_custom WHERE id = ?1", params![id]) {
                    tracing::debug!(error = %e, id = id, "admin sqlite: skill path delete failed");
                }
            }
            PersistMsg::DeleteAgentMemory {
                id,
                layer,
                dcc_name,
                session_id,
                key_prefix,
            } => {
                if let Err(e) =
                    delete_agent_memory_rows(&mut conn, id, layer, dcc_name, session_id, key_prefix)
                {
                    tracing::debug!(error = %e, "admin sqlite: agent memory delete failed");
                }
            }
            PersistMsg::ToolCallEventJson(json) => {
                if let Ok(event) = serde_json::from_str::<meshy_dcc_models::ToolCallEvent>(&json)
                    && let Err(e) = conn.execute(
                        "INSERT OR REPLACE INTO tool_calls \
                         (request_id, session_id, parent_request_id, batch_id, tool_name, skill_name, \
                          dcc_type, instance_id, agent_id, transport, via_gateway, started_at_ms, \
                          duration_ms, success, error_message, error_kind, mcp_method, trace_id, span_id) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
                        params![
                            event.request_id,
                            event.session_id,
                            event.parent_request_id,
                            event.batch_id,
                            event.tool_name,
                            event.skill_name,
                            event.dcc_type,
                            event.instance_id,
                            event.agent_id,
                            event.transport,
                            event.via_gateway.map(|v| v as i64),
                            event.started_at_ms,
                            event.duration_ms,
                            event.success as i64,
                            event.error_message,
                            event.error_kind,
                            event.mcp_method,
                            event.trace_id,
                            event.span_id,
                        ],
                    )
                {
                    tracing::debug!(error = %e, "admin sqlite: tool call event insert failed");
                }
            }
            PersistMsg::SessionUpsertJson(json) => {
                if let Ok(session) = serde_json::from_str::<meshy_dcc_models::Session>(&json) {
                    let end_reason_json = session
                        .end_reason
                        .as_ref()
                        .and_then(|r| serde_json::to_string(r).ok());
                    if let Err(e) = conn.execute(
                        "INSERT OR REPLACE INTO sessions \
                         (session_id, parent_session_id, dcc_type, instance_id, status, \
                          started_at_ms, last_activity_at_ms, ended_at_ms, end_reason_json, \
                          tool_call_count, error_count, core_version, adapter_version, build_sha) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                        params![
                            session.session_id,
                            session.parent_session_id,
                            session.dcc_type,
                            session.instance_id,
                            serde_json::to_string(&session.status).unwrap_or_default(),
                            session.started_at_ms,
                            session.last_activity_at_ms,
                            session.ended_at_ms,
                            end_reason_json,
                            session.tool_call_count as i64,
                            session.error_count as i64,
                            session.core_version,
                            session.adapter_version,
                            session.build_sha,
                        ],
                    ) {
                        tracing::debug!(error = %e, session_id = %session.session_id, "admin sqlite: session upsert failed");
                    }
                }
            }
            PersistMsg::FeedbackReportJson(json) => {
                if let Err(e) = insert_feedback_report(&conn, &json) {
                    tracing::debug!(error = %e, "admin sqlite: feedback report insert failed");
                }
            }
            PersistMsg::SessionEventJson(json) => {
                if let Ok(event) = serde_json::from_str::<serde_json::Value>(&json)
                    && let (Some(session_id), Some(event_type), Some(created_at_ms)) = (
                        event.get("session_id").and_then(|v| v.as_str()).map(|s| s.to_string()),
                        event.get("event_type").and_then(|v| v.as_str()).map(|s| s.to_string()),
                        event.get("created_at_ms").and_then(|v| v.as_i64()),
                    )
                    && let Err(e) = conn.execute(
                        "INSERT INTO session_events (session_id, event_type, event_json, created_at_ms) \
                         VALUES (?1, ?2, ?3, ?4)",
                        params![session_id, event_type, json, created_at_ms],
                    )
                {
                    tracing::debug!(error = %e, "admin sqlite: session event insert failed");
                }
            }
            PersistMsg::ScriptPromotionBumpJson(json) => {
                if let Ok(bump) = serde_json::from_str::<ScriptPromotionBumpJson>(&json)
                    && let Err(e) = bump_script_promotion_counter(&conn, &bump)
                {
                    tracing::debug!(error = %e, "admin sqlite: script promotion bump failed");
                }
            }
        }
        progress.advance();
        n += 1;
        if n.is_multiple_of(128) {
            prune_old_rows(&mut conn, retention_days);
        }
    }
    let _ = conn.execute("PRAGMA optimize", []);
}

fn prune_old_rows(conn: &mut Connection, retention_days: u32) {
    let days = u64::from(retention_days.clamp(1, 3650));
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(days * 86_400))
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let _ = conn.execute("DELETE FROM traces WHERE started_ms < ?1", params![cutoff]);
    let _ = conn.execute("DELETE FROM audits WHERE ts_ms < ?1", params![cutoff]);
    let _ = conn.execute(
        "DELETE FROM sessions WHERE ended_at_ms IS NOT NULL AND ended_at_ms < ?1",
        params![cutoff],
    );
    let _ = conn.execute(
        "DELETE FROM session_events WHERE created_at_ms < ?1",
        params![cutoff],
    );
    let _ = conn.execute(
        "DELETE FROM tool_calls WHERE started_at_ms < ?1",
        params![cutoff],
    );
    let _ = prune_feedback_reports(conn, cutoff);
}

fn prune_deregistered_instances(conn: &mut Connection, keep: usize) {
    let keep = keep.max(1) as i64;
    let _ = conn.execute(
        "DELETE FROM deregistered_instances WHERE id NOT IN (
            SELECT id FROM deregistered_instances ORDER BY ts_ms DESC, id DESC LIMIT ?1
        )",
        params![keep],
    );
}

pub fn read_custom_skill_paths_for_startup(db_path: &Path) -> Vec<PathBuf> {
    let Ok(conn) = Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let mut stmt = match conn.prepare_cached("SELECT path FROM skill_paths_custom ORDER BY id ASC")
    {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map([], |row| {
        let s: String = row.get(0)?;
        Ok(PathBuf::from(s))
    });
    let Ok(rows) = rows else {
        return Vec::new();
    };
    rows.filter_map(|r| r.ok()).collect()
}

fn delete_agent_memory_rows(
    conn: &mut Connection,
    id: Option<i64>,
    layer: Option<String>,
    dcc_name: Option<String>,
    session_id: Option<String>,
    key_prefix: Option<String>,
) -> rusqlite::Result<usize> {
    if let Some(id) = id {
        return conn.execute("DELETE FROM agent_memory WHERE id = ?1", params![id]);
    }
    let mut sql = String::from("DELETE FROM agent_memory WHERE 1 = 1");
    let mut values: Vec<Box<dyn ToSql>> = Vec::new();
    if let Some(value) = non_empty(layer.as_deref()) {
        sql.push_str(" AND layer = ?");
        values.push(Box::new(value.to_owned()));
    }
    if let Some(value) = non_empty(dcc_name.as_deref()) {
        sql.push_str(" AND dcc_name = ?");
        values.push(Box::new(value.to_owned()));
    }
    if let Some(value) = non_empty(session_id.as_deref()) {
        sql.push_str(" AND session_id = ?");
        values.push(Box::new(value.to_owned()));
    }
    if let Some(value) = non_empty(key_prefix.as_deref()) {
        sql.push_str(r" AND key LIKE ? ESCAPE '\'");
        values.push(Box::new(sqlite_like_prefix(value)));
    }
    let refs: Vec<&dyn ToSql> = values.iter().map(|value| value.as_ref()).collect();
    conn.execute(&sql, params_from_iter(refs))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn sqlite_like_prefix(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 1);
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

#[cfg(all(test, feature = "gateway-admin-sqlite"))]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use tempfile::tempdir;

    #[test]
    fn roundtrip_trace_json() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("t.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        let json = r#"{"request_id":"r1","method":"tools/call","started_at":1700000000000,"total_ms":12,"ok":true,"spans":[]}"#;
        lane.try_persist_trace_json(json);
        drop(lane);
        let r = GatewayAdminSqliteReader::new(db);
        let list = r.list_traces_since_json(None, 10);
        assert!(list.iter().any(|s| s.contains("r1")));
    }

    #[test]
    fn flush_makes_every_queued_trace_visible() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("flush.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db, 30).expect("spawn");
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let total = 500;
        for i in 0..total {
            lane.try_persist_trace_json(&format!(
                r#"{{"request_id":"flush-{i}","method":"tools/call","started_at":{},"total_ms":1,"ok":true,"spans":[]}}"#,
                now_ms + i as u64
            ));
        }

        assert!(lane.flush());
        let reader = lane.reader();
        assert_eq!(reader.list_traces_since_json(None, total * 2).len(), total);
        assert!(
            reader
                .get_trace_json(&format!("flush-{}", total - 1))
                .is_some()
        );
    }

    fn trace_json(request_id: &str) -> String {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        format!(
            r#"{{"request_id":"{request_id}","method":"tools/call","started_at":{now_ms},"total_ms":1,"ok":true,"spans":[]}}"#
        )
    }

    /// Take the database's write lock. The writer's next insert then waits
    /// for rusqlite's 5 s busy timeout before it gives up and moves on.
    fn lock_database(db: &Path) -> Connection {
        let conn = Connection::open(db).unwrap();
        conn.execute_batch("BEGIN EXCLUSIVE").unwrap();
        conn
    }

    /// Run `flush` on its own thread, so a flush without a deadline fails the
    /// test instead of hanging it.
    fn timed_flush(lane: &GatewayAdminSqliteLane) -> (bool, Duration) {
        let lane = lane.clone();
        let (done_tx, done_rx) = channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let flushed = lane.flush();
            let _ = done_tx.send((flushed, started.elapsed()));
        });
        done_rx
            .recv_timeout(FLUSH_TIMEOUT + Duration::from_secs(4))
            .expect("flush must give up at its deadline")
    }

    fn assert_gave_up_at_the_deadline((flushed, waited): (bool, Duration)) {
        assert!(!flushed, "the writer cannot have reached the barrier");
        assert!(
            waited >= FLUSH_TIMEOUT - Duration::from_millis(200)
                && waited < FLUSH_TIMEOUT + Duration::from_secs(2),
            "flush waited {waited:?}"
        );
    }

    #[test]
    fn flush_gives_up_after_five_seconds_when_the_writer_is_stuck() {
        assert_eq!(FLUSH_TIMEOUT, Duration::from_secs(5));
        let dir = tempdir().unwrap();
        let db = dir.path().join("stuck.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        assert!(lane.flush(), "the writer is running");

        let lock = lock_database(&db);
        // Three blocked inserts keep the writer busy for about 15 s.
        for i in 0..3 {
            lane.try_persist_trace_json(&trace_json(&format!("stuck-{i}")));
        }
        assert_gave_up_at_the_deadline(timed_flush(&lane));
        drop(lock);
    }

    /// Lock the database, queue `blocked` rows the writer stalls on (about
    /// 5 s each), and fill the queue until only `free` slots are left.
    fn stall_writer(
        lane: &GatewayAdminSqliteLane,
        db: &Path,
        blocked: usize,
        free: usize,
    ) -> Connection {
        let lock = lock_database(db);
        for i in 0..blocked {
            lane.try_persist_trace_json(&trace_json(&format!("blocked-{i}")));
        }
        // Wait until the writer holds the first row and waits on the lock, so
        // the rest of the queue is exactly what this helper fills.
        let progress = &lane.inner.progress;
        let state = progress.state.lock().unwrap();
        let (_state, waited) = progress
            .changed
            .wait_timeout_while(state, Duration::from_secs(10), |state| state.taken < 1)
            .unwrap();
        assert!(!waited.timed_out(), "the writer never took the first row");
        for _ in 0..QUEUE_CAPACITY - (blocked - 1) - free {
            lane.try_persist_trace_json("{}");
        }
        lock
    }

    #[test]
    fn a_waiting_flush_leaves_the_last_queue_slot_to_writes() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("last-slot.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        assert!(lane.flush(), "the writer is running");
        let lock = stall_writer(&lane, &db, 1, 1);

        let waiting = {
            let lane = lane.clone();
            std::thread::spawn(move || lane.flush())
        };
        // Give the flush time to start waiting before the write arrives.
        std::thread::sleep(Duration::from_millis(300));
        lane.try_persist_trace_json(&trace_json("last-slot"));
        drop(lock);

        assert!(
            waiting.join().unwrap(),
            "the writer catches up once unlocked"
        );
        assert!(lane.flush());
        assert!(
            lane.reader().get_trace_json("last-slot").is_some(),
            "the write that took the last free slot was dropped"
        );
    }

    #[test]
    fn flushes_that_time_out_on_a_stuck_writer_leave_the_queue_to_writes() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("polls.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        assert!(lane.flush(), "the writer is running");
        // Three stalled rows keep the writer busy past every flush deadline.
        let free = 3;
        let lock = stall_writer(&lane, &db, 3, free);

        // Admin pages polling while the writer is stuck: every flush gives up.
        let polls: Vec<_> = (0..free)
            .map(|_| {
                let lane = lane.clone();
                std::thread::spawn(move || lane.flush())
            })
            .collect();
        for poll in polls {
            assert!(!poll.join().unwrap());
        }

        // The free slots are still there for real writes.
        for i in 0..free {
            lane.try_persist_trace_json(&trace_json(&format!("after-{i}")));
        }
        drop(lock);
        assert!(lane.flush());
        let reader = lane.reader();
        for i in 0..free {
            assert!(
                reader.get_trace_json(&format!("after-{i}")).is_some(),
                "write after-{i} was dropped"
            );
        }
    }

    #[test]
    fn flush_gives_up_after_five_seconds_when_the_queue_stays_full() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("full.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        assert!(lane.flush(), "the writer is running");

        let lock = lock_database(&db);
        for i in 0..3 {
            lane.try_persist_trace_json(&trace_json(&format!("full-{i}")));
        }
        // Fill the rest of the queue with rows the writer skips without a write.
        for _ in 0..QUEUE_CAPACITY {
            lane.try_persist_trace_json("{}");
        }
        assert_gave_up_at_the_deadline(timed_flush(&lane));
        drop(lock);
    }

    #[test]
    fn roundtrip_audit_json() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("a.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        let row = GatewayAdminAuditPersistedJson {
            timestamp_ms: 1_700_000_000_000,
            request_id: "rid".into(),
            trace_id: Some("trace-rid".into()),
            span_id: None,
            parent_span_id: None,
            method: Some("call".into()),
            instance_id: None,
            session_id: None,
            transport: Some("rest".into()),
            agent_id: Some("agent-1".into()),
            agent_name: Some("Test Agent".into()),
            agent_model: Some("gpt-test".into()),
            actor_id: Some("artist-1".into()),
            actor_name: Some("Layout Artist".into()),
            actor_email_hash: Some("sha256:actor".into()),
            client_platform: Some("custom-http".into()),
            client_os: Some("windows".into()),
            client_host: Some("workstation-7".into()),
            auth_subject: Some("user:artist-1".into()),
            source_ip: Some("192.0.2.44".into()),
            attribution_trust: Some(serde_json::json!({
                "actor_id": "self_reported",
                "auth_subject": "auth",
                "source_ip": "server_derived",
            })),
            parent_request_id: None,
            action: "x".into(),
            dcc_type: Some("maya".into()),
            success: true,
            error: None,
            duration_ms: Some(5),
            script_execution: Some(serde_json::json!({
                "sha256": "a".repeat(64),
                "reused": true,
                "reuse_key": "asset-builder",
            })),
            token_accounting: Some(serde_json::json!({
                "response_format": "toon",
                "saved_tokens": 12,
            })),
            llm_usage: None,
        };
        lane.try_persist_audit_json(&serde_json::to_string(&row).unwrap());
        drop(lane);
        let r = GatewayAdminSqliteReader::new(db);
        let list = r.list_audits_recent_json(10);
        assert_eq!(list.len(), 1);
        let back: GatewayAdminAuditPersistedJson = serde_json::from_str(&list[0]).unwrap();
        assert_eq!(back.request_id, "rid");
        assert_eq!(back.transport.as_deref(), Some("rest"));
        assert_eq!(back.agent_id.as_deref(), Some("agent-1"));
        assert_eq!(back.actor_id.as_deref(), Some("artist-1"));
        assert_eq!(back.client_platform.as_deref(), Some("custom-http"));
        assert_eq!(back.source_ip.as_deref(), Some("192.0.2.44"));
        assert_eq!(back.attribution_trust.unwrap()["auth_subject"], "auth");
        assert_eq!(back.script_execution.unwrap()["reuse_key"], "asset-builder");
        assert_eq!(back.token_accounting.unwrap()["saved_tokens"], 12);
    }

    #[test]
    fn roundtrip_skill_path_add_list_delete() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("sp.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        assert!(lane.try_add_skill_path("/tmp/skills/maya".to_string()));
        assert!(lane.try_add_skill_path("/tmp/skills/houdini".to_string()));
        // Wait for writer to process
        drop(lane);

        let r = GatewayAdminSqliteReader::new(db.clone());
        let paths = r.list_custom_skill_paths();
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().any(|(_, p)| p == "/tmp/skills/maya"));
        assert!(paths.iter().any(|(_, p)| p == "/tmp/skills/houdini"));

        // Delete the first path
        let id_maya = paths
            .iter()
            .find(|(_, p)| p == "/tmp/skills/maya")
            .unwrap()
            .0;
        let lane2 = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        assert!(lane2.try_delete_skill_path(id_maya));
        drop(lane2);

        let r2 = GatewayAdminSqliteReader::new(db);
        let paths2 = r2.list_custom_skill_paths();
        assert_eq!(paths2.len(), 1);
        assert_eq!(paths2[0].1, "/tmp/skills/houdini");
    }

    #[test]
    fn roundtrip_deregistered_instance_json_keeps_latest_100() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("deregistered.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        for i in 0..105 {
            let row = GatewayDeregisteredInstanceJson {
                timestamp_ms: 1_700_000_000_000 + i,
                reason: "probe failure".into(),
                dcc_type: "maya".into(),
                instance_id: format!("instance-{i:03}"),
                entry: serde_json::json!({ "port": 18800 + i }),
            };
            lane.try_persist_deregistered_instance_json(&serde_json::to_string(&row).unwrap());
        }
        drop(lane);

        let rows = GatewayAdminSqliteReader::new(db).list_deregistered_instances_json(150);
        assert_eq!(rows.len(), 100);
        assert!(rows[0].contains("instance-104"));
        assert!(!rows.iter().any(|row| row.contains("instance-000")));
    }

    #[test]
    fn list_and_delete_agent_memory_rows() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("memory.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        drop(lane);

        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        let insert_memory = |key: &str, score: f64, payload: &str| {
            conn.execute(
                "INSERT INTO agent_memory \
                 (layer, key, session_id, dcc_name, score, created_unix_secs, payload_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params!["longterm", key, "longterm", "maya", score, 10.0f64, payload],
            )
            .unwrap();
        };
        insert_memory(
            "pattern:tool_call:create_cube:ok",
            2.0,
            r#"{"tool_name":"create_cube","ok_count":2,"fail_count":0}"#,
        );
        insert_memory(
            "pattern:tool_call:maya_python__execute:fail",
            -1.0,
            r#"{"tool_name":"maya_python__execute","ok_count":0,"fail_count":1}"#,
        );
        insert_memory(
            "pattern:tool_call:mayaXpython__execute:fail",
            -1.0,
            r#"{"tool_name":"mayaXpython__execute","ok_count":0,"fail_count":1}"#,
        );
        insert_memory(
            "pattern:tool_call:maya%python__execute:ok",
            1.0,
            r#"{"tool_name":"maya%python__execute","ok_count":1,"fail_count":0}"#,
        );
        insert_memory(
            "pattern:tool_call:mayaZpython__execute:ok",
            1.0,
            r#"{"tool_name":"mayaZpython__execute","ok_count":1,"fail_count":0}"#,
        );
        drop(conn);

        let reader = GatewayAdminSqliteReader::new(db.clone());
        let rows = reader.list_agent_memory_json(
            Some("longterm"),
            Some("maya"),
            None,
            Some("pattern:"),
            10,
        );
        assert_eq!(rows.len(), 5);
        assert!(rows[0].contains("create_cube"));
        let rows = reader.list_agent_memory_json(
            Some("longterm"),
            Some("maya"),
            None,
            Some("pattern:tool_call:maya_python"),
            10,
        );
        assert_eq!(rows.len(), 1);
        assert!(rows[0].contains("maya_python__execute"));
        let rows = reader.list_agent_memory_json(
            Some("longterm"),
            Some("maya"),
            None,
            Some("pattern:tool_call:maya%python"),
            10,
        );
        assert_eq!(rows.len(), 1);
        assert!(rows[0].contains("maya%python__execute"));
        assert!(
            reader
                .list_agent_memory_json(None, None, Some("missing-session"), None, 10)
                .is_empty()
        );

        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        assert!(lane.try_delete_agent_memory(
            None,
            Some("longterm".into()),
            Some("maya".into()),
            None,
            Some("pattern:tool_call:maya_python".into()),
        ));
        assert!(lane.try_delete_agent_memory(
            None,
            Some("longterm".into()),
            Some("maya".into()),
            None,
            Some("pattern:tool_call:maya%python".into()),
        ));
        drop(lane);

        let rows =
            GatewayAdminSqliteReader::new(db).list_agent_memory_json(None, None, None, None, 10);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|row| row.contains("create_cube")));
        assert!(rows.iter().any(|row| row.contains("mayaXpython__execute")));
        assert!(rows.iter().any(|row| row.contains("mayaZpython__execute")));
        assert!(!rows.iter().any(|row| row.contains("maya_python__execute")));
        assert!(!rows.iter().any(|row| row.contains("maya%python__execute")));
    }

    #[test]
    fn duplicate_path_insert_is_noop() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("dup.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        assert!(lane.try_add_skill_path("/tmp/dup".to_string()));
        assert!(lane.try_add_skill_path("/tmp/dup".to_string())); // INSERT OR IGNORE
        drop(lane);

        let r = GatewayAdminSqliteReader::new(db);
        let paths = r.list_custom_skill_paths();
        assert_eq!(paths.len(), 1);
    }

    #[test]
    fn read_custom_skill_paths_for_startup_works() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("startup.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        assert!(lane.try_add_skill_path("/opt/skills/blender".to_string()));
        drop(lane);

        let paths = read_custom_skill_paths_for_startup(&db);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0], PathBuf::from("/opt/skills/blender"));
    }

    #[test]
    fn prune_old_rows_removes_expired() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("prune.sqlite");
        // Open and create schema
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        // Insert a trace with a very old timestamp (1 ms)
        conn.execute(
            "INSERT INTO traces (request_id, started_ms, trace_json) VALUES (?1, ?2, ?3)",
            params![
                "old-req",
                1i64,
                r#"{"request_id":"old-req","started_at":1}"#
            ],
        )
        .unwrap();
        // Insert a recent trace
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        conn.execute(
            "INSERT INTO traces (request_id, started_ms, trace_json) VALUES (?1, ?2, ?3)",
            params![
                "new-req",
                now_ms,
                r#"{"request_id":"new-req","started_at":0}"#
            ],
        )
        .unwrap();

        // Prune with retention = 1 day (old trace should be removed)
        let mut conn = conn;
        prune_old_rows(&mut conn, 1);

        let r = GatewayAdminSqliteReader::new(db);
        let traces = r.list_traces_since_json(None, 100);
        assert_eq!(traces.len(), 1);
        assert!(traces[0].contains("new-req"));
    }

    #[test]
    fn experiment_events_are_projected_from_the_existing_session_timeline() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("experiments.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn");
        for event in [
            json!({
                "session_id": "maya-run-a",
                "event_type": "experiment.created",
                "created_at_ms": 10,
                "experiment_id": "exp-a",
                "name": "Maya scene validation"
            }),
            json!({
                "session_id": "maya-run-a",
                "event_type": "experiment.run.running",
                "created_at_ms": 20,
                "experiment_id": "exp-a",
                "run_id": "run-a"
            }),
            json!({
                "session_id": "maya-run-a",
                "event_type": "experiment.run.passed",
                "created_at_ms": 20,
                "experiment_id": "exp-a",
                "run_id": "run-a"
            }),
            json!({
                "session_id": "houdini-run-b",
                "event_type": "experiment.created",
                "created_at_ms": 30,
                "experiment_id": "exp-b",
                "name": "Houdini render validation"
            }),
        ] {
            lane.try_persist_session_event_json(&event.to_string());
        }
        drop(lane);

        let reader = GatewayAdminSqliteReader::new(db);
        let experiments = reader.list_experiments_json(10);
        assert_eq!(experiments.len(), 2);
        assert!(experiments[0].contains("exp-b"));

        let events = reader.list_experiment_events_json("exp-a", 10);
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|event| event.contains("exp-a")));
        assert!(events.last().unwrap().contains("experiment.run.passed"));
    }

    /// The `experiment_id` predicate must be applied in SQL ahead of `LIMIT`.
    ///
    /// Filtering in Rust after a bounded scan silently drops an experiment's
    /// newest events once other experiments contribute more rows than the scan
    /// window, which made a live experiment look empty.
    #[test]
    fn experiment_events_survive_a_flood_of_newer_foreign_events() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("experiments.sqlite");
        // Spawn the lane only to lay down the schema, then seed directly: the
        // async lane uses a bounded try_send channel and drops events once it
        // fills, which would mask the query behaviour under test.
        drop(GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn"));

        let mut conn = Connection::open(&db).expect("open");
        let tx = conn.transaction().expect("transaction");
        let seed = |tx: &rusqlite::Transaction<'_>,
                    session: &str,
                    event_type: &str,
                    created_at_ms: i64,
                    experiment_id: &str|
         -> rusqlite::Result<()> {
            let event_json = json!({
                "session_id": session,
                "event_type": event_type,
                "created_at_ms": created_at_ms,
                "experiment_id": experiment_id,
            })
            .to_string();
            tx.execute(
                "INSERT INTO session_events (session_id, event_type, created_at_ms, event_json)                  VALUES (?1, ?2, ?3, ?4)",
                params![session, event_type, created_at_ms, event_json],
            )?;
            Ok(())
        };

        // The experiment under test is the oldest row in the timeline.
        seed(&tx, "run-old", "experiment.created", 1, "exp-old").expect("seed");
        // A second experiment floods the timeline with newer rows, far past any
        // bounded scan window.
        for index in 0..12_000_i64 {
            seed(
                &tx,
                "run-noise",
                "experiment.run.running",
                100 + index,
                "exp-noise",
            )
            .expect("seed noise");
        }
        tx.commit().expect("commit");

        let reader = GatewayAdminSqliteReader::new(db);
        let events = reader.list_experiment_events_json("exp-old", 10);
        assert_eq!(
            events.len(),
            1,
            "an experiment must stay visible regardless of newer foreign events"
        );
        assert!(events[0].contains("exp-old"));
    }

    #[test]
    fn reader_reuses_persistent_ro_connection_across_queries() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("reuse.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db, 30).expect("spawn");
        lane.try_persist_trace_json(&trace_json("reuse-1"));
        assert!(lane.flush());

        let reader = lane.reader();
        assert_eq!(reader.pool.open_count(), 0, "pool must open lazily");

        for _ in 0..10 {
            let traces = reader.list_traces_since_json(None, 10);
            assert_eq!(traces.len(), 1);
            assert!(reader.get_trace_json("reuse-1").is_some());
        }
        assert_eq!(
            reader.pool.open_count(),
            1,
            "sequential reads should reuse a single persistent RO connection"
        );
    }

    #[test]
    fn reader_opens_lazily_when_database_appears_later() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("lazy.sqlite");

        // Reader created before the DB file exists.
        let reader = GatewayAdminSqliteReader::new(db.clone());
        assert!(reader.list_traces_since_json(None, 10).is_empty());
        assert!(reader.get_trace_json("lazy-1").is_none());
        assert_eq!(reader.pool.open_count(), 0);

        // Database is created later by the lane.
        let lane = GatewayAdminSqliteLane::spawn(db, 30).expect("spawn");
        lane.try_persist_trace_json(&trace_json("lazy-1"));
        assert!(lane.flush());

        assert!(reader.get_trace_json("lazy-1").is_some());
        assert_eq!(reader.list_traces_since_json(None, 10).len(), 1);
        assert_eq!(reader.pool.open_count(), 1);
    }

    // Windows SQLite opens the database without delete sharing, so removing a
    // file while `reader` retains an idle pooled connection fails with a
    // sharing violation; Unix `(dev, ino)` identity tracks unlink-and-recreate.
    #[cfg(unix)]
    #[test]
    fn reader_recovers_when_database_file_is_replaced() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("replaced.sqlite");

        let lane1 = GatewayAdminSqliteLane::spawn(db.clone(), 30).expect("spawn 1");
        lane1.try_persist_trace_json(&trace_json("before-replace"));
        assert!(lane1.flush());
        let reader = lane1.reader();
        assert!(reader.get_trace_json("before-replace").is_some());
        drop(lane1);

        // Delete and recreate the DB file at the same path.
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", db.display(), suffix));
        }
        assert!(reader.list_traces_since_json(None, 10).is_empty());

        let lane2 = GatewayAdminSqliteLane::spawn(db, 30).expect("spawn 2");
        lane2.try_persist_trace_json(&trace_json("after-replace"));
        assert!(lane2.flush());

        assert!(reader.get_trace_json("before-replace").is_none());
        assert!(reader.get_trace_json("after-replace").is_some());
    }

    #[test]
    fn reader_supports_concurrent_threads_safely() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("concurrent.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db, 30).expect("spawn");
        for i in 0..20 {
            lane.try_persist_trace_json(&trace_json(&format!("conc-{i}")));
        }
        assert!(lane.flush());

        let reader = lane.reader();
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let r = reader.clone();
                std::thread::spawn(move || {
                    for i in 0..20 {
                        let list = r.list_traces_since_json(None, 50);
                        assert_eq!(list.len(), 20);
                        let id = format!("conc-{}", (t + i) % 20);
                        assert!(r.get_trace_json(&id).is_some());
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn upsert_feedback_finding_does_not_rerun_ddl_per_call() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("findings.sqlite");
        let lane = GatewayAdminSqliteLane::spawn(db, 30).expect("spawn");
        assert_eq!(lane.inner.ddl_runs.load(Ordering::Relaxed), 1);

        for i in 0..5 {
            let row = FeedbackFindingInsert {
                repo: "meshy-dev/meshy-dcc-core".to_string(),
                fingerprint:
                    "sha256:0000000000000000000000000000000000000000000000000000000000000001"
                        .to_string(),
                issues_url: None,
                route_rationale: None,
                dcc_type: "maya".to_string(),
                phase: "call".to_string(),
                severity: "degraded".to_string(),
                observed_at_ms: 1_700_000_000_000 + i,
                report_json: r#"{"summary":"test"}"#.to_string(),
            };
            let persisted = lane.upsert_feedback_finding(&row).expect("upsert");
            assert_eq!(persisted.occurrence_count, i + 1);
        }

        assert_eq!(
            lane.inner.ddl_runs.load(Ordering::Relaxed),
            1,
            "SCHEMA DDL must run only once at initialization"
        );
        assert_eq!(lane.list_feedback_findings(10).len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn upsert_feedback_finding_follows_database_path_switch_while_old_file_stays_intact() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let db_a = dir.path().join("a.sqlite");
        let db_b = dir.path().join("b.sqlite");
        let active_link = dir.path().join("active.sqlite");
        symlink(&db_a, &active_link).expect("symlink to db_a");

        let lane = GatewayAdminSqliteLane::spawn(active_link.clone(), 30).expect("spawn");
        let make_row = |fp_tail: &str, seen_ms: i64| FeedbackFindingInsert {
            repo: "meshy-dev/meshy-dcc-core".to_string(),
            fingerprint: format!(
                "sha256:000000000000000000000000000000000000000000000000000000000000{fp_tail}"
            ),
            issues_url: None,
            route_rationale: None,
            dcc_type: "maya".to_string(),
            phase: "call".to_string(),
            severity: "degraded".to_string(),
            observed_at_ms: seen_ms,
            report_json: r#"{"summary":"switch-test"}"#.to_string(),
        };

        let before = make_row("0001", 1_700_000_000_001);
        let persisted_before = lane.upsert_feedback_finding(&before).expect("upsert db_a");
        assert_eq!(persisted_before.occurrence_count, 1);

        // Retarget symlink from db_a -> db_b while keeping db_a intact on disk.
        let tmp_link = dir.path().join("active.sqlite.next");
        symlink(&db_b, &tmp_link).expect("symlink to db_b");
        std::fs::rename(&tmp_link, &active_link).expect("atomic symlink swap");

        let after = make_row("0002", 1_700_000_000_002);
        let persisted_after = lane.upsert_feedback_finding(&after).expect("upsert db_b");
        assert_eq!(persisted_after.occurrence_count, 1);

        // The lane reader and direct reader on db_b must see the post-switch finding.
        assert!(
            lane.get_feedback_finding(&after.repo, &after.fingerprint)
                .is_some(),
            "lane reader must see finding written after path switch"
        );
        let reader_b = GatewayAdminSqliteReader::new(db_b);
        assert!(
            reader_b
                .get_feedback_finding(&after.repo, &after.fingerprint)
                .is_some(),
            "new database file must contain the post-switch finding"
        );
        // The old database file must NOT have received the post-switch write.
        let reader_a = GatewayAdminSqliteReader::new(db_a);
        assert!(
            reader_a
                .get_feedback_finding(&after.repo, &after.fingerprint)
                .is_none(),
            "old database file must not receive writes after symlink retarget"
        );
        assert!(
            reader_a
                .get_feedback_finding(&before.repo, &before.fingerprint)
                .is_some()
        );
    }
}
