//! Hub 4 can keep committed projects in its SQLite write-ahead log.
//! Even a read-only SQLite connection may create or update shared memory.
//! Only open SQLite on a private snapshot, never on the live database.
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;

use super::{Projects, local, unity_project};

const MAX_BYTES: u64 = 16 * 1024 * 1024;

fn stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = local(path)?;
    (meta.is_file() && meta.len() <= MAX_BYTES).then_some((meta.len(), meta.modified().ok()?))
}

fn snapshot(folder: &Path) -> Option<tempfile::TempDir> {
    let db = folder.join("hub.db");
    let wal = folder.join("hub.db-wal");
    let main = stamp(&db)?;
    let log = match wal.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        _ => Some(stamp(&wal)?),
    };
    let mut builder = tempfile::Builder::new();
    builder.prefix("meshy-hub-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let scratch = builder.tempdir().ok()?;
    for (source, (size, _)) in [(&db, main)].into_iter().chain(log.map(|v| (&wal, v))) {
        let mut input = fs::File::open(source).ok()?.take(size + 1);
        let mut output = fs::File::create_new(scratch.path().join(source.file_name()?)).ok()?;
        if io::copy(&mut input, &mut output).ok()? != size {
            return None;
        }
    }
    // Don't combine different generations across a concurrent checkpoint.
    if stamp(&db)? != main || stamp(&wal) != log {
        return None;
    }
    Some(scratch)
}

#[derive(Deserialize)]
struct Details {
    title: String,
    version: String,
    #[serde(rename = "lastModified")]
    last_modified: Option<u64>,
}

pub(super) fn projects(folder: &Path) -> Option<Projects> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let scratch = snapshot(folder)?;
    let db = Connection::open_with_flags(
        scratch.path().join("hub.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .ok()?;
    db.busy_timeout(Duration::ZERO).ok()?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")
        .ok()?;
    // A different schema is a cache miss, distinct from a supported but
    // empty list. Reject views, virtual tables and generated columns.
    let supported: bool = db
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_list('projects')
                         WHERE schema = 'main' AND type = 'table')
            AND (SELECT count(*) FROM pragma_table_xinfo('projects', 'main')
                 WHERE hidden = 0 AND (name, upper(type)) IN
                    (('path','TEXT'), ('data','TEXT'), ('updated_at','INTEGER'))) = 3",
            [],
            |row| row.get(0),
        )
        .ok()?;
    if !supported || Instant::now() >= deadline {
        return None;
    }
    let mut statement = db
        .prepare(
            "SELECT path, data, updated_at FROM main.projects ORDER BY updated_at DESC LIMIT 2048",
        )
        .ok()?;
    let mut records = statement.query([]).ok()?;
    let mut rows = Projects::new();
    while let Some(record) = records.next().ok()? {
        if Instant::now() >= deadline {
            return None;
        }
        let (Ok(path), Ok(data), Ok(updated)) = (
            record.get_ref(0).ok()?.as_str(),
            record.get_ref(1).ok()?.as_str(),
            record.get::<_, i64>(2),
        ) else {
            continue;
        };
        let Ok(updated) = u64::try_from(updated) else {
            continue;
        };
        if data.len() > 64 * 1024 || path.len() > 32768 {
            continue;
        }
        let Ok(details) = serde_json::from_str::<Details>(data) else {
            continue;
        };
        unity_project(
            &mut rows,
            Path::new(path),
            Some(&details.title),
            Some(&details.version),
            Some(details.last_modified.unwrap_or(updated)),
        );
    }
    Some(rows)
}
