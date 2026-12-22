//! Node-local digest → item ID hints. Only the authenticated UDS routes here.
use super::{
    HINT_SLOTS, HINT_TIMEOUT, HistoryResult, LocalHistory, Request, Response, Result, hex_arg,
    private_file, send, unavailable,
};
use crate::history::{MAINTENANCE_IDLE, MAINTENANCE_STEP, retention::HIGH_WATER_PERCENT};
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
// Charge the database and its journals to the existing authority quota.
const MAX_INDEX_BYTES: u64 = 4 << 30;
const MAX_PINNED_WAL: u64 = 8 << 20;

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
            budget: 0,
        };
        // A failed quota query must not be interpreted as a request to erase the index.
        let Ok(budget) = reserve(history, capacity) else {
            return hints;
        };
        hints.budget = budget;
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
                    oversized |= name == FILE && size > data_budget(self.budget, PAGE);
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
        self.check_wal(db)?;
        let result = put(db, &entries);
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
    // Backup readers can pin old WAL frames. Refuse further cache writes while pinned;
    // an increased database quota must not turn this into a huge checkpoint.
    fn check_wal(&self, db: &Connection) -> Result<()> {
        let wal = self.dir.join("reasoning.sqlite3-wal");
        match wal.metadata() {
            Ok(m) if m.len() > (self.budget / 8).min(MAX_PINNED_WAL) => {
                if pragma(db, "PRAGMA wal_checkpoint(TRUNCATE)")? != 0 {
                    return Err(unavailable());
                }
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(unavailable()),
            _ => (),
        }
        Ok(())
    }

    pub(super) async fn maintain(self: Arc<Self>, mut stop: tokio::sync::oneshot::Receiver<()>) {
        let mut pass = None;
        let mut delay = MAINTENANCE_IDLE;
        loop {
            tokio::select! {
                _ = &mut stop => break,
                _ = tokio::time::sleep(delay) => (),
            }
            let hints = self.clone();
            let Ok(next) = tokio::task::spawn_blocking(move || {
                let next = hints.reclaim(&mut pass).unwrap_or(MAINTENANCE_IDLE);
                (pass, next)
            })
            .await
            else {
                break;
            };
            (pass, delay) = next;
        }
    }

    fn reclaim(&self, pass: &mut Option<Pass>) -> Result<Duration> {
        // The reader and the ordinary history writer are independent of this lock.
        let Ok(mut writer) = self.db.try_lock() else {
            return Ok(MAINTENANCE_STEP);
        };
        let Some(db) = writer.as_mut() else {
            return Ok(MAINTENANCE_IDLE);
        };
        let max = pragma(db, "PRAGMA max_page_count")?;
        let used =
            pragma(db, "PRAGMA page_count")?.saturating_sub(pragma(db, "PRAGMA freelist_count")?);
        if pass.is_none() && used * 100 >= max * HIGH_WATER_PERCENT {
            let Some(last) = db
                .query_row(
                    "SELECT rowid FROM hints ORDER BY rowid DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?
            else {
                return Ok(MAINTENANCE_IDLE);
            };
            *pass = Some(Pass {
                last,
                target: used.saturating_sub(max.div_ceil(5)),
            });
        }
        let Some(active) = pass else {
            return Ok(MAINTENANCE_IDLE);
        };
        if used <= active.target {
            *pass = None;
            return Ok(MAINTENANCE_IDLE);
        }
        self.check_wal(db)?;
        // The rowid range excludes all verified inserts and refreshes since this pass began.
        let removed = db
            .prepare_cached(DELETE_COLD)?
            .execute(params![active.last, BATCH as i64])?;
        if removed < BATCH {
            *pass = None;
            return Ok(MAINTENANCE_IDLE);
        }
        Ok(if used * 100 >= max * 90 {
            MAINTENANCE_STEP
        } else {
            Duration::from_millis(40)
        })
    }
}

struct Pass {
    last: i64,
    target: u64,
}

const DELETE_COLD: &str = "DELETE FROM hints WHERE rowid IN
    (SELECT rowid FROM hints WHERE rowid <= ? ORDER BY rowid LIMIT ?)";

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
fn reserve(history: &LocalHistory, capacity: u64) -> rusqlite::Result<u64> {
    let db = &history.db;
    let size = pragma(db, "PRAGMA page_size")?;
    let max = pragma(db, "PRAGMA max_page_count")?;
    let allocated = pragma(db, "PRAGMA page_count")?;
    let live = allocated.saturating_sub(pragma(db, "PRAGMA freelist_count")?);
    // Keep at least the ordinary allocation floor and up to 256 MiB of growth.
    let headroom = (max / 16).clamp(8, (256 << 20) / size);
    // Reducing max_page_count must never trigger a history reclamation pass.
    // Live pages drive the high-water mark; allocated pages also include reusable space.
    let below_watermark = (live + headroom) * 100 / HIGH_WATER_PERCENT + 1;
    let history_floor = (allocated + headroom).max(below_watermark);
    let ceiling = (capacity / 8).min(MAX_INDEX_BYTES) / size;
    let mut pages = max.saturating_sub(history_floor).min(ceiling);
    // Keep an established partition stable over restarts, even when the history
    // writer is mid-reclamation. A legacy database keeps its allocated pages.
    if pages < ceiling {
        let prior = previous_budget(&history.directory.join(FILE)).unwrap_or(0);
        pages = pages.max(
            (prior / size)
                .min(ceiling)
                .min(max.saturating_sub(allocated)),
        );
    }
    if pages * size < 32 * PAGE {
        return Ok(0);
    }
    let actual = pragma(db, &format!("PRAGMA max_page_count={}", max - pages))?;
    Ok(max.saturating_sub(actual) * size)
}

fn previous_budget(path: &std::path::Path) -> Option<u64> {
    private_file(path, false, false, false).ok()?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    db.busy_timeout(Duration::ZERO).ok()?;
    let value = db
        .query_row("SELECT bytes FROM quota WHERE rowid=1", [], |r| {
            r.get::<_, i64>(0)
        })
        .ok()?;
    value.try_into().ok()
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

const WAL_ALLOWANCE: u64 = 256 << 20;

fn data_budget(budget: u64, page_size: u64) -> u64 {
    // Standard WAL writes touch at most 128 small mappings per transaction. Reserve
    // 256 MiB for the pinned tail, one transaction, frame headers and shared memory.
    // Small stores and rollback journals retain room for a full copy of the database.
    let conservative = budget * 2 / 5;
    if page_size == PAGE {
        conservative.max(budget.saturating_sub(WAL_ALLOWANCE))
    } else {
        conservative
    }
}

fn connect(path: &std::path::Path, budget: u64) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::ZERO)?;
    db.execute_batch("PRAGMA page_size=4096; PRAGMA cache_spill=OFF;")?;
    let size = pragma(&db, "PRAGMA page_size")?;
    let pages = data_budget(budget, size) / size;
    if budget >= 4 << 20 && size == PAGE {
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
                          PRAGMA wal_autocheckpoint=64; PRAGMA journal_size_limit=524288;",
        )?;
    } else {
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;")?;
    }
    if pages < 4 || pragma(&db, &format!("PRAGMA max_page_count={pages}"))? != pages {
        return Err(rusqlite::Error::InvalidQuery);
    }
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS hints(digest BLOB NOT NULL UNIQUE, id TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS quota(bytes INTEGER NOT NULL);",
    )?;
    db.execute(
        "INSERT INTO quota(rowid,bytes) VALUES (1,?1)
                ON CONFLICT(rowid) DO UPDATE SET bytes=?1 WHERE bytes<>?1",
        [budget as i64],
    )?;
    Ok(db)
}

// Only a verified put moves a digest to the tail. REPLACE assigns a fresh rowid.
fn put(db: &mut Connection, entries: &[([u8; 32], &str)]) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    {
        let mut stmt = tx.prepare_cached("INSERT OR REPLACE INTO hints(digest,id) VALUES (?,?)")?;
        for (key, id) in entries {
            stmt.execute(params![key, id])?;
        }
    }
    tx.commit()
}
