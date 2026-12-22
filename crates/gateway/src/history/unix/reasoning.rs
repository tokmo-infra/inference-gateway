//! Node-local digest → item ID hints. Only the authenticated UDS routes here.
use super::{
    HINT_SLOTS, HINT_TIMEOUT, HistoryResult, LocalHistory, Request, Response, Result, hex_arg,
    private_file, send, unavailable,
};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use std::{fs, io, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    net::UnixStream,
    sync::{Mutex, Semaphore},
    time::timeout,
};

const PAGE: u64 = 4096;
const BATCH: usize = 128;
const FILE: &str = "reasoning.sqlite3";

#[cfg(test)]
#[path = "reasoning_tests.rs"]
mod tests;

pub(super) struct Hints {
    slots: Arc<Semaphore>,
    db: Mutex<Option<Connection>>,
    reader: Mutex<Option<Connection>>,
    dir: PathBuf,
    budget: u64,
}

impl Hints {
    pub(super) fn new(history: &LocalHistory, capacity: u64) -> Self {
        let mut hints = Self {
            slots: Arc::new(Semaphore::new(HINT_SLOTS)),
            db: Mutex::new(None),
            reader: Mutex::new(None),
            dir: history.directory.clone(),
            budget: reserve(&history.db, capacity).unwrap_or(0),
        };
        // A missing, unsafe or broken cache must never gate the history service.
        if let Ok((db, reader)) = hints.open() {
            *hints.db.get_mut() = Some(db);
            *hints.reader.get_mut() = Some(reader);
        }
        hints
    }

    pub(super) async fn serve(
        self: Arc<Self>,
        io: &mut UnixStream,
        req: Request,
    ) -> io::Result<()> {
        let Ok(slot) = self.slots.clone().try_acquire_owned() else {
            return timeout(
                HINT_TIMEOUT,
                send(io, &serde_json::to_vec(&Response::Error(503))?),
            )
            .await?;
        };
        let (result, _slot) = tokio::task::spawn_blocking(move || (self.call(req), slot)).await?;
        let reply = result.map_or_else(|e| Response::Error(e.status), Response::Ok);
        timeout(HINT_TIMEOUT, send(io, &serde_json::to_vec(&reply)?)).await?
    }

    fn open(&self) -> Result<(Connection, Connection)> {
        let path = self.dir.join(FILE);
        let mut oversized = false;
        let mut total = 0;
        for name in [
            FILE,
            "reasoning.sqlite3-journal",
            "reasoning.sqlite3-wal",
            "reasoning.sqlite3-shm",
        ] {
            match private_file(&self.dir.join(name), false, true, false) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(_) => return Err(unavailable()),
                Ok(f) => {
                    let size = f.metadata().or_unavailable()?.len();
                    total += size;
                    oversized |= name == FILE && size > self.budget * 2 / 5;
                }
            }
        }
        if oversized || total > self.budget {
            self.discard()?;
        }
        if self.budget == 0 {
            return Err(unavailable());
        }
        private_file(&path, true, true, false).or_unavailable()?;
        let db = match connect(&path, self.budget) {
            Err(e) if corrupt(&e) => {
                self.discard()?;
                private_file(&path, true, true, true).or_unavailable()?;
                connect(&path, self.budget)?
            }
            result => result?,
        };
        // A WAL checkpoint or a slow fsync must not serialize lookup behind the writer.
        let reader = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        reader.busy_timeout(Duration::ZERO)?;
        Ok((db, reader))
    }

    fn discard(&self) -> Result<()> {
        for name in [
            "reasoning.sqlite3-journal",
            "reasoning.sqlite3-wal",
            "reasoning.sqlite3-shm",
            FILE,
        ] {
            let path = self.dir.join(name);
            match private_file(&path, false, true, false) {
                Ok(_) => fs::remove_file(path).or_unavailable()?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(_) => return Err(unavailable()),
            }
        }
        Ok(())
    }

    fn call(&self, req: Request) -> Result<Value> {
        let Request { op, args } = req;
        let connection = if op == "reasoning_get" {
            &self.reader
        } else {
            &self.db
        };
        let mut guard = connection.blocking_lock();
        let db = guard.as_mut().ok_or_else(unavailable)?;
        if op == "reasoning_cap" && args.is_empty() {
            return Ok(json!(1));
        }
        if !(1..=BATCH).contains(&args.len()) {
            return Err(unavailable());
        }
        if op == "reasoning_get" {
            let mut stmt = db.prepare_cached("SELECT id FROM hints WHERE digest=?")?;
            let mut ids = Vec::with_capacity(args.len());
            for key in &args {
                let id: Option<String> = stmt.query_row([digest(key)?], |r| r.get(0)).optional()?;
                ids.push(Value::from(id.filter(|id| valid_id(id))));
            }
            return Ok(Value::Array(ids));
        }
        if op != "reasoning_put" {
            return Err(unavailable());
        }
        let mut entries = Vec::with_capacity(args.len());
        for arg in &args {
            let Some([key, Value::String(id)]) = arg.as_array().map(Vec::as_slice) else {
                return Err(unavailable());
            };
            if !valid_id(id) {
                return Err(unavailable());
            }
            entries.push((digest(key)?, id.as_str()));
        }
        // An external backup may pin the WAL despite autocheckpoint. Leave room for
        // an entire dirty database plus frame headers before starting another batch.
        let wal = self.dir.join("reasoning.sqlite3-wal");
        match wal.metadata() {
            Ok(m) if m.len() > self.budget / 8 => {
                if pragma(db, "PRAGMA wal_checkpoint(TRUNCATE)")? != 0 {
                    return Err(unavailable());
                }
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(unavailable()),
            _ => (),
        }
        let result = put(db, &entries).or_else(|e| {
            if e.sqlite_error_code() != Some(ErrorCode::DiskFull) {
                return Err(e);
            }
            // A full transaction rolls back. Free one slice separately and retry once.
            evict(db)?;
            put(db, &entries)
        });
        if result.as_ref().is_err_and(corrupt) {
            // Rebuild only under the writer then reader locks, with both files closed.
            let mut reader = self.reader.blocking_lock();
            drop(reader.take());
            drop(guard.take());
            if let Ok((db, read)) = self.discard().and_then(|_| self.open()) {
                *guard = Some(db);
                *reader = Some(read);
            }
        }
        result?;
        Ok(Value::Bool(true))
    }
}

fn digest(key: &Value) -> Result<[u8; 32]> {
    let mut digest = [0; 32];
    hex::decode_to_slice(hex_arg(key)?, &mut digest).or_unavailable()?;
    Ok(digest)
}

fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

// Set the ordinary limit only after legacy startup and schema adoption. Preserve its
// journal allowance and every allocated page, even if the old file is nearly full.
fn reserve(db: &Connection, capacity: u64) -> rusqlite::Result<u64> {
    let size = pragma(db, "PRAGMA page_size")?;
    let max = pragma(db, "PRAGMA max_page_count")?;
    let room = max.saturating_sub(pragma(db, "PRAGMA page_count")?);
    // Keep at least the ordinary allocation floor and up to 256 MiB of growth.
    let headroom = (max / 16).clamp(8, (256 << 20) / size);
    let pages = room
        .saturating_sub(headroom)
        .min((capacity / 8).min(64 << 20) / size);
    if pages * size < 32 * PAGE {
        return Ok(0);
    }
    let actual = pragma(db, &format!("PRAGMA max_page_count={}", max - pages))?;
    Ok(max.saturating_sub(actual) * size)
}

fn pragma(db: &Connection, sql: &str) -> rusqlite::Result<u64> {
    db.prepare_cached(sql)?
        .query_row([], |r| r.get::<_, u32>(0).map(u64::from))
}

fn corrupt(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

fn connect(path: &std::path::Path, budget: u64) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::ZERO)?;
    db.execute_batch("PRAGMA page_size=4096; PRAGMA cache_spill=OFF;")?;
    let size = pragma(&db, "PRAGMA page_size")?;
    let pages = budget * 2 / 5 / size;
    // A single connection owns the sidecar. Keep a full batch of dirty pages
    // plus the checkpoint threshold inside its allowance, including WAL headers.
    if budget >= 4 << 20 && size == PAGE {
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
                          PRAGMA wal_autocheckpoint=64; PRAGMA journal_size_limit=524288;",
        )?;
    } else {
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;")?;
    }
    if pages < 3 || pragma(&db, &format!("PRAGMA max_page_count={pages}"))? != pages {
        return Err(rusqlite::Error::InvalidQuery);
    }
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS hints(digest BLOB NOT NULL UNIQUE, id TEXT NOT NULL);",
    )?;
    Ok(db)
}

fn evict(db: &Connection) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM hints WHERE rowid IN (SELECT rowid FROM hints ORDER BY rowid LIMIT ?)",
        [BATCH as i64],
    )?;
    Ok(())
}

// Only a verified put moves a digest to the tail. REPLACE assigns a fresh rowid.
fn put(db: &mut Connection, entries: &[([u8; 32], &str)]) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    let used =
        pragma(&tx, "PRAGMA page_count")?.saturating_sub(pragma(&tx, "PRAGMA freelist_count")?);
    if used * 5 >= pragma(&tx, "PRAGMA max_page_count")? * 4 {
        evict(&tx)?;
    }
    {
        let mut stmt = tx.prepare_cached("INSERT OR REPLACE INTO hints(digest,id) VALUES (?,?)")?;
        for (key, id) in entries {
            stmt.execute(params![key, id])?;
        }
    }
    tx.commit()
}
