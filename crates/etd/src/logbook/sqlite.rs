//! The archive's SQLite files beside its transcripts: the search index
//! (`search.rs`) and the table of tokens (`usage.rs`). Each is a copy of what
//! the transcripts say, never a source: a broken one, or one of another
//! version, is deleted and made again from the transcripts.
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::Context;
use rusqlite::{Connection, ErrorCode};
use tracing::warn;

/// One of the files: its tables, and the version that goes up when they
/// change or when the same lines give other rows.
pub(super) struct Schema {
    /// For the log: `logbook search`.
    pub(super) name: &'static str,
    /// `BEGIN; CREATE …;` without the `COMMIT`.
    pub(super) tables: &'static str,
    pub(super) version: i64,
}

/// `work` with the file at `path`, which is made when there is none. A
/// broken one is made again, once.
pub(super) fn with_index<T>(
    slot: &mut Option<Connection>,
    path: &Path,
    schema: &Schema,
    mut work: impl FnMut(&mut Connection) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut run = |slot: &mut Option<Connection>| {
        let index = match slot {
            Some(index) => index,
            None => slot.insert(open(path, schema)?),
        };
        work(index)
    };
    match run(slot) {
        Err(e) if broken(&e) => {
            warn!("{}: {}: {e:#}; making it again", schema.name, path.display());
            *slot = None;
            remove(path)?;
            run(slot)
        }
        done => done,
    }
}

fn broken(e: &anyhow::Error) -> bool {
    let code = e.chain().find_map(|e| e.downcast_ref::<rusqlite::Error>()?.sqlite_error_code());
    matches!(code, Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase))
}

pub(super) fn remove(path: &Path) -> anyhow::Result<()> {
    for end in ["", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(end);
        crate::retention::remove(Path::new(&file)).with_context(|| format!("remove {}", file.display()))?;
    }
    Ok(())
}

fn open(path: &Path, schema: &Schema) -> anyhow::Result<Connection> {
    let index = connect(path)?;
    let version: i64 = index.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == schema.version {
        return Ok(index);
    }
    drop(index);
    remove(path)?;
    let index = connect(path)?;
    index.execute_batch(&format!("{} PRAGMA user_version = {}; COMMIT;", schema.tables, schema.version))?;
    Ok(index)
}

fn connect(path: &Path) -> anyhow::Result<Connection> {
    // For this user only, as the transcripts; SQLite gives its other files
    // the same mode.
    std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path).with_context(|| format!("make {}", path.display()))?;
    let index = Connection::open(path)?;
    // A stop loses the last changes at most, and they are read again.
    // `secure_delete`: the text of a removed transcript is overwritten.
    index
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY; PRAGMA secure_delete = ON;")?;
    Ok(index)
}
