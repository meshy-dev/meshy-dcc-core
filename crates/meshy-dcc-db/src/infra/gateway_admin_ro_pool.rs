//! Small pool of persistent read-only SQLite connections for
//! [`super::gateway_admin_sqlite::GatewayAdminSqliteReader`].
//!
//! Keeping a few read-only connections open lets `rusqlite::Connection::prepare_cached`
//! actually reuse compiled statements across admin queries while lazily opening
//! when the database file appears and recovering cleanly if the file is replaced
//! or a query hits a connection/schema error.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

/// Maximum number of idle read-only connections retained in the pool.
const RO_POOL_CAPACITY: usize = 4;

/// Busy timeout applied to every read-only connection so concurrent WAL
/// checkpoints/writes never fail immediately with `SQLITE_BUSY`.
const RO_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(not(unix))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileIdentity;

pub(super) fn current_file_identity(path: &Path) -> Option<FileIdentity> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        Some(FileIdentity)
    }
}

struct PooledConn {
    conn: Connection,
    file_id: FileIdentity,
}

pub(super) struct ReadOnlyPool {
    path: PathBuf,
    idle: Mutex<Vec<PooledConn>>,
    #[cfg(test)]
    open_count: AtomicUsize,
}

impl ReadOnlyPool {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            idle: Mutex::new(Vec::with_capacity(RO_POOL_CAPACITY)),
            #[cfg(test)]
            open_count: AtomicUsize::new(0),
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    pub(super) fn open_count(&self) -> usize {
        self.open_count.load(Ordering::Relaxed)
    }

    fn open_connection(&self) -> Option<PooledConn> {
        let file_id = current_file_identity(&self.path)?;
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        conn.busy_timeout(RO_BUSY_TIMEOUT).ok()?;
        conn.execute_batch("PRAGMA query_only = ON;").ok()?;
        #[cfg(test)]
        self.open_count.fetch_add(1, Ordering::Relaxed);
        Some(PooledConn { conn, file_id })
    }

    fn checkout(&self) -> Option<(PooledConn, bool)> {
        let Some(current_id) = current_file_identity(&self.path) else {
            if let Ok(mut idle) = self.idle.lock() {
                idle.clear();
            }
            return None;
        };

        if let Ok(mut idle) = self.idle.lock() {
            while let Some(pooled) = idle.pop() {
                if pooled.file_id == current_id {
                    return Some((pooled, true));
                }
            }
        }

        self.open_connection().map(|pooled| (pooled, false))
    }

    fn checkin(&self, pooled: PooledConn) {
        if let Ok(mut idle) = self.idle.lock()
            && idle.len() < RO_POOL_CAPACITY
        {
            idle.push(pooled);
        }
    }

    /// Run `f` against a pooled read-only connection.
    ///
    /// If `f` returns a connection/schema error on a reused connection, the bad
    /// connection is discarded and the query is retried once on a freshly opened
    /// connection. `QueryReturnedNoRows` is treated as a healthy empty result.
    pub(super) fn with_conn<T, F>(&self, mut f: F) -> Option<T>
    where
        F: FnMut(&Connection) -> rusqlite::Result<T>,
    {
        let (pooled, reused) = self.checkout()?;
        match f(&pooled.conn) {
            Ok(value) => {
                self.checkin(pooled);
                Some(value)
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                self.checkin(pooled);
                None
            }
            Err(_) => {
                drop(pooled);
                if !reused {
                    return None;
                }
                let fresh = self.open_connection()?;
                match f(&fresh.conn) {
                    Ok(value) => {
                        self.checkin(fresh);
                        Some(value)
                    }
                    Err(rusqlite::Error::QueryReturnedNoRows) => {
                        self.checkin(fresh);
                        None
                    }
                    Err(_) => None,
                }
            }
        }
    }
}
