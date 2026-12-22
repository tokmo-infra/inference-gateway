//! Background reclamation of previous_response_id chains. Never called by room/read/write.
use super::{Connection, LocalHistory, Result, now, params};
use std::time::{Duration, Instant};
use rusqlite::{OptionalExtension, Transaction};

// Keep the five-column schema and the existing session_expiry index. Older gateways
// read seconds; Unix microseconds sort by last use and look live to rollback readers.
const MICROS: f64 = 1_000_000.;
const LEGACY_CEILING: f64 = 1_000_000_000_000.;

pub(super) fn stamp() -> f64 {
    now() * MICROS
}

pub(super) fn adopt_live_roots(db: &Connection) -> Result<()> {
    // Keep the old order. Do not recover expired roots. No transcript is decoded.
    let cutoff = now();
    while db.execute(
        "UPDATE sessions SET expires=(expires-86400)*?1 WHERE rowid IN (
         SELECT rowid FROM sessions WHERE expires>?2 AND expires<?3 ORDER BY expires LIMIT 512)",
        params![MICROS, cutoff, LEGACY_CEILING],
    )? != 0 {}
    Ok(())
}

fn free_pages(db: &Connection) -> Result<(u64, u64)> {
    let pages = |pragma| {
        db.prepare_cached(pragma)?.query_row([], |row| row.get::<_, u32>(0).map(u64::from))
    };
    let max = pages("PRAGMA max_page_count")?;
    let used = pages("PRAGMA page_count")? - pages("PRAGMA freelist_count")?;
    Ok((max, max.saturating_sub(used)))
}

pub(super) fn can_allocate(db: &Connection) -> Result<bool> {
    Ok(free_pages(db)?.1 >= 8)
}

#[derive(Default)]
pub(super) struct Policy {
    pass: Option<(f64, u64)>,
    interval: Option<Duration>,
    conversations_due: Option<Instant>,
    ordinary_next: bool,
}

const TURNS: usize = 32;
const SLICE: Duration = Duration::from_micros(500);
const BATCH_BYTES: u64 = 512 * 1024;
pub(super) const HIGH_WATER_PERCENT: u64 = 80;

impl LocalHistory {
    // One FIFO turn at a time. Sleep after releasing the writer, including under load.
    pub(super) fn maintenance_delay(&mut self) -> Duration {
        match self.locked(|db| db.maintain()) {
            Ok(true) => self.retention.interval.unwrap_or(super::MAINTENANCE_STEP),
            _ => super::MAINTENANCE_IDLE,
        }
    }

    pub(super) fn maintain(&mut self) -> Result<bool> {
        let start = Instant::now();
        if !std::mem::take(&mut self.retention.ordinary_next)
            && (self.exclusive || cfg!(test))
            && self.retention.conversations_due.is_none_or(|t| t <= start)
        {
            let more = self.cleanup_conversations(now())?;
            self.retention.conversations_due = Some(start + if more {
                Duration::from_millis(40)
            } else { Duration::from_secs(30) });
            if more {
                self.retention.ordinary_next = true;
                self.retention.interval = None;
                return Ok(true);
            }
        }
        let tx = self.db.transaction()?;
        let (max, free) = free_pages(&tx)?;
        let used = (max - free) * 100 / max;
        if self.retention.pass.is_none() && used >= HIGH_WATER_PERCENT {
            self.retention.pass = Some((stamp(), free + max.div_ceil(5)));
        }
        self.retention.interval = self.retention.pass.map(|_| match used {
            95.. => super::MAINTENANCE_STEP,
            90.. => Duration::from_millis(25),
            _ => Duration::from_millis(100),
        });
        let mut pass = self.retention.pass.filter(|&(_, goal)| free < goal);
        let mut remaining = TURNS;
        let mut bytes = 0;
        let mut more = true;
        while remaining != 0 && bytes < BATCH_BYTES
            && (remaining == TURNS || start.elapsed() < SLICE)
        {
            // A zero deadline is a durable tombstone. Even after restart, a
            // partially removed chain is invisible to readers and rollback builds.
            let cutoff = pass.map_or_else(now, |(before, _)| before);
            let candidate = tx.prepare_cached(
                "SELECT root,expires FROM sessions INDEXED BY session_expiry
                 WHERE expires<? ORDER BY expires LIMIT 1",
            )?.query_row([cutoff], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))).optional()?;
            let Some((root, expiry)) = candidate else {
                pass = None;
                more = false;
                break;
            };
            if let Some((_, goal)) = pass
                && expiry > now() && remaining != TURNS && free_pages(&tx)?.1 >= goal
            {
                pass = None;
                more = false;
                break;
            }
            let (n, size) = remove_prefix(&tx, &root, remaining, BATCH_BYTES - bytes)?;
            remaining -= n.max(1);
            bytes += size;
        }
        tx.commit()?;
        self.retention.pass = pass;
        Ok(more || self.retention.conversations_due.is_some_and(|t| t <= start + Duration::from_millis(40)))
    }
}

// Read only rowids and BLOB lengths, never the conversation. A single turn is
// the minimum SQLite delete unit. Keep the root until the last chunk is gone.
fn remove_prefix(tx: &Transaction<'_>, root: &str, limit: usize, budget: u64) -> Result<(usize, u64)> {
    let mut count = 0;
    let mut size = 0;
    let mut last = None;
    {
        let mut stmt = tx.prepare_cached(
            "SELECT rowid,length(input)+length(output) FROM turns INDEXED BY turns_root
             WHERE root=? ORDER BY rowid LIMIT ?",
        )?;
        let mut rows = stmt.query(params![root, limit as i64])?;
        while let Some(row) = rows.next()? {
            size += u64::from(row.get::<_, u32>(1)?);
            last = Some(row.get::<_, i64>(0)?);
            count += 1;
            if size >= budget { break; }
        }
    }
    if let Some(id) = last {
        tx.prepare_cached("DELETE FROM turns INDEXED BY turns_root WHERE root=? AND rowid<=?")?
            .execute(params![root, id])?;
    }
    let left: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM turns WHERE root=?)")?
        .query_row([root], |r| r.get(0))?;
    tx.prepare_cached(if left {
        "UPDATE sessions SET expires=0 WHERE root=? AND expires<>0"
    } else {
        "DELETE FROM sessions WHERE root=?"
    })?.execute([root])?;
    Ok((count, size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::make_id;
    use serde_json::{Value, json};

    fn write(db: &mut LocalHistory, root: &str, parent: Option<&str>, size: usize) -> String {
        let id = make_id("a", root);
        db.dispatch("write", &[json!(id), json!("scope"), json!("model"), json!(parent),
            json!(["x".repeat(size)]), json!([])]).unwrap();
        id
    }

    #[test]
    fn adopts_live_roots_but_does_not_revive_old_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let mut db = LocalHistory::open(&path, 1 << 20, 86400.).unwrap();
        let a = write(&mut db, &"a".repeat(32), None, 40);
        let b = write(&mut db, &"b".repeat(32), None, 40);
        db.db.execute("UPDATE sessions SET expires=CASE WHEN root=? THEN ? ELSE ? END",
            params!["a".repeat(32), now()+600., now()-1.]).unwrap();
        drop(db);
        let mut db = LocalHistory::open(&path, 1 << 20, 86400.).unwrap();
        let used: f64 = db.db.query_row("SELECT expires FROM sessions WHERE root=?", ["a".repeat(32)], |r| r.get(0)).unwrap();
        assert!(used > LEGACY_CEILING && used < stamp());
        db.dispatch("cleanup", &[]).unwrap();
        db.dispatch("read", &[json!(a), json!("scope"), json!("model")]).unwrap();
        assert_eq!(db.dispatch("read", &[json!(b), json!("scope"), json!("model")]).unwrap_err().status, 404);
    }

    #[test]
    fn pressure_evicts_cold_whole_roots_and_reuses_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let mut db = LocalHistory::open(&path, 4 << 20, 86400.).unwrap();
        let hot = write(&mut db, &"a".repeat(32), None, 24_576);
        let recent = write(&mut db, &"e".repeat(32), None, 24_576);
        let cold = write(&mut db, &"b".repeat(32), None, 12_288);
        let branch = write(&mut db, &"b".repeat(32), Some(&cold), 12_288);
        let mut last = String::new();
        for i in 1..200 {
            if free_pages(&db.db).unwrap().1 < 17 { break; }
            last = write(&mut db, &format!("{i:032x}"), None, 24_576);
        }
        let read = |id: &str| [json!(id),json!("scope"),json!("model")];
        db.dispatch("read", &read(&recent)).unwrap();
        assert_eq!(db.dispatch("read", &[json!(cold), json!("other"), json!("model")]).unwrap_err().status, 404);
        let (max, free) = free_pages(&db.db).unwrap();
        assert!(free < 17);
        let new = make_id("a", &"f".repeat(32));
        assert_eq!(db.dispatch("room", &read(&new)).unwrap(), true);
        // No synchronous reclamation, even for a write that cannot fit.
        let bad = [json!(new), json!("scope"), json!("model"), Value::Null,
                   json!(["x".repeat(131_072)]), json!([])];
        assert_eq!(db.dispatch("write", &bad).unwrap_err().status, 507);
        assert_eq!(free_pages(&db.db).unwrap().1, free);
        let child = write(&mut db, &"a".repeat(32), Some(&hot), 4096);
        let start = free_pages(&db.db).unwrap().1;
        for _ in 0..100 {
            if db.dispatch("cleanup", &[]).unwrap() != true { break; }
        }
        assert!(db.retention.pass.is_none());
        let reusable = free_pages(&db.db).unwrap().1;
        assert!((start + max/5..=start + max/5+10).contains(&reusable), "{reusable} / {max}");
        assert_eq!(db.dispatch("read", &read(&branch)).unwrap_err().status, 404);
        assert_eq!(db.db.query_row("SELECT count(*) FROM turns WHERE root=?", ["b".repeat(32)], |r| r.get::<_,i64>(0)).unwrap(), 0);
        db.dispatch("read", &read(&last)).unwrap();
        db.dispatch("read", &read(&recent)).unwrap();
        let size = std::fs::metadata(path.join("responses.sqlite3")).unwrap().len();
        write(&mut db, &"f".repeat(32), None, 32_768);
        assert_eq!(std::fs::metadata(path.join("responses.sqlite3")).unwrap().len(), size);
        drop(db);
        let mut db = LocalHistory::open(&path, 4 << 20, 86400.).unwrap();
        let restored = db.dispatch("read", &read(&child)).unwrap();
        assert_eq!(restored.as_array().map(Vec::len), Some(2));
        assert_eq!(db.dispatch("read", &read(&cold)).unwrap_err().status, 404);
    }

    #[test]
    fn incomplete_cleanup_is_invisible_and_resumes_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let mut db = LocalHistory::open(&path, 4 << 20, 86400.).unwrap();
        let root = "a".repeat(32);
        let first = write(&mut db, &root, None, 128);
        let mut last = first;
        for _ in 0..TURNS { last = write(&mut db, &root, Some(&last), 128); }
        let request = [json!(last), json!("scope"), json!("model")];
        db.db.execute("UPDATE sessions SET expires=0", []).unwrap();
        let other = std::fs::File::open(path.join("responses.lock")).unwrap();
        fs2::FileExt::lock_exclusive(&other).unwrap();
        assert_eq!(db.dispatch("cleanup", &[]).unwrap(), true);
        drop(other);
        let rows = |db: &LocalHistory| db.db.query_row("SELECT count(*) FROM turns", [],
            |r| r.get::<_, u32>(0)).unwrap();
        assert_eq!(rows(&db), TURNS as u32 + 1);
        assert_eq!(db.dispatch("cleanup", &[]).unwrap(), true);
        assert_eq!(rows(&db), 1);
        drop(db);
        let mut db = LocalHistory::open(&path, 4 << 20, 86400.).unwrap();
        assert_eq!(db.dispatch("read", &request).unwrap_err().status, 404);
        db.dispatch("cleanup", &[]).unwrap();
        assert_eq!(rows(&db), 0);
    }

    #[test]
    fn cleanup_accelerates_with_pressure_and_preserves_continuous_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = LocalHistory::open(&dir.path().join("db"), 8 << 20, 86400.).unwrap();
        let hot = write(&mut db, &"a".repeat(32), None, 64);
        let read = [json!(hot), json!("scope"), json!("model")];
        let mut i = 0;
        for (percent, ms) in [(77, 1000), (82, 100), (92, 25), (97, 10)] {
            let used = loop {
                let (max, free) = free_pages(&db.db).unwrap();
                if (max - free) * 100 >= max * percent { break max - free; }
                write(&mut db, &format!("{i:032x}"), None, 32768);
                i += 1;
            };
            db.dispatch("read", &read).unwrap();
            assert_eq!(db.maintenance_delay(), Duration::from_millis(ms));
            if percent < 80 { continue; }
            let (max, free) = free_pages(&db.db).unwrap();
            assert!(max - free < used);
        }
        db.dispatch("read", &read).unwrap();
    }

    #[test]
    fn yields_between_batches_and_protects_newly_read_roots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let mut db = LocalHistory::open(&path, 12 << 20, 86400.).unwrap();
        let tx = db.db.transaction().unwrap();
        let input = serde_json::to_vec(&json!(["x".repeat(6144)])).unwrap();
        let start = stamp() - 1_000_000.;
        for i in 0..1000 {
            let root = format!("{i:032x}");
            let id = format!("resp_shim_a_{root}_{i:032x}");
            tx.execute("INSERT INTO sessions VALUES(?,'scope','model',?,?)",
                params![root, start + i as f64, input.len() as i64 + 2]).unwrap();
            tx.execute("INSERT INTO turns VALUES(?,?,NULL,?,?)",
                params![id, root, input, b"[]"]).unwrap();
        }
        tx.commit().unwrap();
        let pages = free_pages(&db.db).unwrap();
        let max = pages.0 - pages.1 + 16;
        db.db.execute_batch(&format!("PRAGMA max_page_count={max};")).unwrap();
        assert_eq!(db.dispatch("cleanup", &[]).unwrap(), true);
        let read = |i: u32| [json!(format!("resp_shim_a_{i:032x}_{i:032x}")), json!("scope"), json!("model")];
        db.dispatch("read", &read(40)).unwrap();
        for _ in 0..1000 {
            if db.dispatch("cleanup", &[]).unwrap() != true { break; }
        }
        assert!(db.retention.pass.is_none());
        assert!(free_pages(&db.db).unwrap().1 >= max/5);
        db.dispatch("read", &read(40)).unwrap();
        assert_eq!(db.dispatch("read", &read(41)).unwrap_err().status, 404);
    }
}
