//! The WAL reader and the background writer never share a disk I/O lock.
//! Leases pin a generation; retirement fences new readers before unlink.
use super::*;
use rusqlite::{Connection, OptionalExtension, params};
use std::{collections::HashSet, io::Write, sync::atomic::AtomicI64};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
fn db_bytes(row: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<u64> {
    let n: i64 = row.get(i)?;
    u64::try_from(n).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(i, n))
}
type Identity = (String, i64);
const RECEIPT: &str = "image-receipt";
const EXPIRED: &str = "disk_cache_expired";
const EVICTED: &str = "disk_cache_evicted";
const INVALID: &str = "disk_cache_invalidated";
#[derive(Clone)]
pub struct Generation {
    key: String,
    created: i64,
    expires: Arc<AtomicI64>,
}
impl Generation {
    fn new(key: String, created: i64, expires: i64) -> Self {
        Self {
            key,
            created,
            expires: Arc::new(AtomicI64::new(expires)),
        }
    }
    fn id(&self) -> Identity {
        (self.key.clone(), self.created)
    }
    pub fn expired(&self) -> bool {
        self.expires.load(Relaxed) <= now()
    }
}
#[derive(Default)]
struct Activity {
    pins: HashMap<Identity, usize>,
    touches: HashMap<Identity, (i64, i64, i64)>,
    order: std::collections::VecDeque<Identity>,
    invalid: HashSet<Identity>,
    saving: HashSet<Identity>,
}
pub struct Lease {
    pub generation: Generation,
    pub path: PathBuf,
    pub file: Option<File>,
    pub mime: String,
    pub changed: bool,
    pub receipt: bool,
    pub size: u64,
    pub first: Vec<u8>,
    cache: Arc<Cache>,
    _permit: tokio::sync::OwnedSemaphorePermit,
    _receipt: Option<tokio::sync::OwnedSemaphorePermit>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut a = self.cache.activity.lock().unwrap();
        let id = self.generation.id();
        let n = a.pins.get_mut(&id).unwrap();
        *n -= 1;
        if *n == 0 {
            a.pins.remove(&id);
            if a.invalid.contains(&id) { self.cache.wake.notify_one(); }
        }
    }
}

fn receipt(ctx: &Context, g: &Generation, digest: &str, size: u64) -> Vec<u8> {
    // Canonical field order is part of the v1 checksum, including the unprefixed key.
    let payload = serde_json::to_vec(&json!({
        "created": g.created, "digest": digest, "key": &g.key[1..], "kind": "image",
        "mime": ctx.mime, "policy": ctx.policy(), "profile": ctx.profile,
        "scope": ctx.scope, "size": size, "version": 1
    }))
    .unwrap();
    let mut bytes = Sha256::digest(&payload).to_vec();
    bytes.extend(payload);
    bytes
}
fn valid_receipt(l: &Lease, ctx: &Context, source: Option<(&str, u64)>) -> bool {
    let Ok(fields) = serde_json::from_slice::<Value>(&l.first[32..]) else {
        return false;
    };
    let (Some(d), Some(n)) = (fields["digest"].as_str(), fields["size"].as_u64()) else {
        return false;
    };
    valid_key(d)
        && (1..=256 * MIB).contains(&n)
        && source.is_none_or(|s| s == (d, n))
        && l.first == receipt(ctx, &l.generation, d, n)
}

pub struct Cache {
    root: PathBuf,
    reader: Mutex<Connection>,
    _lock: File,
    capacity: u64,
    ttl: i64,
    used: AtomicU64,
    entries: AtomicU64,
    activity: Mutex<Activity>,
    counts: Mutex<HashMap<&'static str, u64>>,
    writer: tokio::sync::Mutex<Connection>,
    reclaim: AtomicBool,
    wake: Notify,
    lookups: Arc<Semaphore>,
    leases: Arc<Semaphore>,
    receipts: Arc<Semaphore>,
    lanes: [Semaphore; 3],
}
impl Cache {
    pub fn open(cfg: &Config, paths: &[PathBuf]) -> Result<Self> {
        let root = cfg.cache.clone();
        config::private_dir(&root)?;
        let m = root.symlink_metadata()?;
        if !m.is_dir()
            || m.uid() != unsafe { libc::geteuid() }
            || m.mode() & 0o077 != 0
            || paths
                .iter()
                .any(|p| p.metadata().map_or(true, |d| d.dev() != m.dev()))
        {
            return Err("need private cache on spool filesystem".into());
        }
        let lock = config::lock(&root)?;
        let db = Connection::open_with_flags(
            root.join("index-v1.sqlite3"),
            rusqlite::OpenFlags::default() | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS entries (
                key TEXT PRIMARY KEY, scope TEXT NOT NULL, profile TEXT NOT NULL,
                source_mime TEXT NOT NULL, mime TEXT NOT NULL, size INTEGER NOT NULL,
                charge INTEGER NOT NULL, expires INTEGER NOT NULL, used INTEGER NOT NULL,
                policy TEXT NOT NULL DEFAULT '', created INTEGER NOT NULL DEFAULT 0,
                kind TEXT NOT NULL DEFAULT 'image', changed INTEGER NOT NULL DEFAULT 1
            );
            CREATE INDEX IF NOT EXISTS expiry ON entries(expires,key);
            CREATE INDEX IF NOT EXISTS lru ON entries(used,key);",
        )?;
        for (col, ty) in [
            ("policy", "TEXT NOT NULL DEFAULT ''"),
            ("created", "INTEGER NOT NULL DEFAULT 0"),
            ("kind", "TEXT NOT NULL DEFAULT 'image'"),
            ("changed", "INTEGER NOT NULL DEFAULT 1"),
        ] {
            if !db.column_exists(None, "entries", col)? {
                db.execute_batch(&format!("ALTER TABLE entries ADD COLUMN {col} {ty}"))?;
                if col == "policy" {
                    db.execute("UPDATE entries SET expires=0", [])?;
                }
            }
        }
        let (used, entries) = db.query_row(
            "SELECT coalesce(sum(charge),0),count(*) FROM entries",
            [],
            |r| Ok((db_bytes(r, 0)?, db_bytes(r, 1)?)),
        )?;
        let reader = Connection::open_with_flags(
            root.join("index-v1.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        reader.busy_timeout(Duration::ZERO)?;
        Ok(Self {
            root,
            reader: Mutex::new(reader),
            _lock: lock,
            capacity: cfg.capacity,
            ttl: cfg.ttl,
            used: used.into(),
            entries: entries.into(),
            activity: Mutex::default(),
            counts: Mutex::default(),
            writer: tokio::sync::Mutex::new(db),
            reclaim: AtomicBool::new(false),
            wake: Notify::new(),
            lookups: Arc::new(Semaphore::new(64)),
            leases: Arc::new(Semaphore::new(64)),
            receipts: Arc::new(Semaphore::new(8)),
            lanes: [Semaphore::new(4), Semaphore::new(4), Semaphore::new(2)],
        })
    }
    pub fn generation(&self, key: &str, native: bool) -> Generation {
        let t = now();
        Generation::new(
            if native {
                format!("r{key}")
            } else {
                key.to_string()
            },
            t,
            t + self.ttl,
        )
    }
    fn path(&self, key: &str) -> PathBuf {
        self.root.join(&key[..1]).join(key)
    }
    pub fn count(&self, k: &'static str) {
        *self.counts.lock().unwrap().entry(k).or_default() += 1;
    }
    pub fn health(&self, v: &mut Value) {
        let counts = self.counts.lock().unwrap();
        for k in [
            "disk_cache_hits",
            "disk_cache_misses",
            "disk_cache_writes",
            EXPIRED,
            EVICTED,
            INVALID,
            "disk_cache_errors",
            "disk_cache_skipped",
            "disk_cache_evicted_bytes",
            "disk_cache_lookup_timeouts",
        ] {
            v[k] = json!(counts.get(k).copied().unwrap_or_default())
        }
        v["disk_cache_max_bytes"] = json!(self.capacity);
        v["disk_cache_bytes"] = json!(self.used.load(Relaxed));
        v["disk_cache_entries"] = json!(self.entries.load(Relaxed));
        v["disk_cache_ttl_seconds"] = json!(self.ttl / 1_000_000_000);
    }
    pub fn invalidate(&self, g: &Generation) {
        let mut a = self.activity.lock().unwrap();
        let id = g.id();
        if a.invalid.len() < 128 && a.invalid.insert(id.clone()) && !a.pins.contains_key(&id) {
            self.wake.notify_one();
        }
    }
    pub fn touch(&self, g: &Generation) -> bool {
        let mut a = self.activity.lock().unwrap();
        let t = now();
        let id = g.id();
        let old = a.touches.get(&id);
        if a.invalid.contains(&id) || old.map_or_else(|| g.expires.load(Relaxed), |v| v.2) <= t {
            return false;
        }
        if old.is_none() && a.order.len() >= 16384 {
            self.wake.notify_one();
            self.count("disk_cache_skipped");
            return true;
        }
        let first = old.map_or(t, |v| v.0);
        if old.is_none() {
            a.order.push_back(id.clone());
            if a.order.len() == 64 { self.wake.notify_one(); }
        }
        a.touches.insert(id, (first, t, t + self.ttl));
        g.expires.store(t + self.ttl, Relaxed);
        true
    }

    pub async fn get(
        self: &Arc<Self>,
        key: &str,
        ctx: &Context,
        allow: bool,
        source: Option<(&str, u64)>,
    ) -> Option<Lease> {
        let Ok(permit) = self.lookups.clone().try_acquire_owned() else {
            self.count("disk_cache_skipped");
            return None;
        };
        let cache = self.clone();
        let ctx = ctx.clone();
        let key = key.to_owned();
        let source = source.map(|(d, n)| (d.to_string(), n));
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            cache.lookup(
                &key,
                &ctx,
                allow,
                source.as_ref().map(|(d, n)| (d.as_str(), *n)),
            )
        });
        match timeout(Duration::from_millis(50), task).await {
            Ok(Ok(Ok(Some(l)))) if self.touch(&l.generation) => {
                self.count("disk_cache_hits");
                Some(l)
            }
            Ok(Ok(Ok(_))) => {
                self.count("disk_cache_misses");
                None
            }
            Err(_) => {
                self.count("disk_cache_lookup_timeouts");
                None
            }
            _ => {
                self.count("disk_cache_errors");
                None
            }
        }
    }
    fn lookup(
        self: &Arc<Self>,
        key: &str,
        ctx: &Context,
        allow: bool,
        source: Option<(&str, u64)>,
    ) -> Result<Option<Lease>> {
        let internal = if allow && ctx.image() {
            format!("r{key}")
        } else {
            key.to_string()
        };
        let db = self.reader.lock().unwrap();
        let row = db
            .query_row(
                "SELECT key,mime,size,created,expires,policy,kind,changed
               FROM entries WHERE key IN (?,?) AND scope=? AND profile=? AND source_mime=?
               ORDER BY key LIMIT 1",
                params![key, internal, ctx.scope, ctx.profile, ctx.mime],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        db_bytes(r, 2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, bool>(7)?,
                    ))
                },
            )
            .optional()?;
        let Some((stored, mime, size, created, expires, policy, kind, changed)) = row
        else {
            return Ok(None);
        };
        let is_receipt = stored != key;
        if kind != if is_receipt { RECEIPT } else { ctx.kind } {
            return Ok(None);
        }
        let id = (stored.clone(), created);
        let (expires, invalid) = {
            let a = self.activity.lock().unwrap();
            if a.saving.contains(&id) { return Ok(None); }
            (
                a.touches.get(&id).map_or(expires, |v| v.2),
                a.invalid.contains(&id),
            )
        };
        if expires <= now() {
            return Ok(None);
        }
        let g = Generation::new(stored, created, expires);
        let path = self.path(&g.key);
        let valid = !invalid
            && policy == ctx.policy()
            && !mime.is_empty()
            && http::HeaderValue::from_str(&mime).is_ok()
            && if is_receipt {
                !changed && mime == ctx.mime && (33..=1024).contains(&size)
            } else {
                !ctx.image() || changed
            };
        if !valid {
            self.invalidate(&g);
            return Ok(None);
        }
        let permit = self.leases.clone().try_acquire_owned();
        let rpermit = if is_receipt {
            self.receipts.clone().try_acquire_owned().ok()
        } else {
            None
        };
        let lane = if is_receipt {
            2
        } else if ctx.image() {
            0
        } else {
            1
        };
        let (Ok(permit), Ok(_read)) = (permit, self.lanes[lane].try_acquire()) else {
            self.count("disk_cache_skipped");
            return Ok(None);
        };
        if is_receipt && rpermit.is_none() {
            self.count("disk_cache_skipped");
            return Ok(None);
        }
        *self
            .activity
            .lock()
            .unwrap()
            .pins
            .entry(id.clone())
            .or_default() += 1;
        drop(db);
        let mut lease = Lease {
            generation: g,
            path,
            file: None,
            mime,
            changed,
            receipt: is_receipt,
            size,
            first: vec![0; size.min(262144) as usize],
            cache: self.clone(),
            _permit: permit,
            _receipt: rpermit,
        };
        // The pin now protects this generation; slow open/stat never serializes other hits.
        let Ok(file) = open_checked(&lease.path, size) else {
            self.invalidate(&lease.generation);
            return Ok(None);
        };
        let f = lease.file.insert(file);
        if f.read_exact_at(&mut lease.first, 0).is_err()
            || is_receipt && (f.metadata()?.len() != size || !valid_receipt(&lease, ctx, source))
        {
            self.invalidate(&lease.generation);
            return Ok(None);
        }
        Ok(Some(lease))
    }
    fn flush(&self, db: &Connection) -> Result<bool> {
        // Snapshot the front without popping it: a failed transaction is retryable.
        let (count, pending) = {
            let a = self.activity.lock().unwrap();
            let n = a.order.len().min(64);
            let pending = a.order.iter().take(n).filter(|id| !a.saving.contains(*id))
                .filter_map(|id| a.touches.get(id).map(|v| (id.clone(), *v))).collect::<Vec<_>>();
            (n, pending)
        };
        if count == 0 { return Ok(false); }
        let tx = db.unchecked_transaction()?;
        let mut done = Vec::new();
        for (id, v) in pending {
            tx.execute(
                "UPDATE entries SET used=max(used,?),expires=? WHERE key=? AND created=? AND expires>?",
                params![v.1, v.2, id.0, id.1, v.0],
            )?;
            done.push((id, v));
        }
        tx.commit()?;
        let mut a = self.activity.lock().unwrap();
        for (id, v) in done {
            if a.touches.get(&id) == Some(&v) {
                a.touches.remove(&id);
            }
        }
        for _ in 0..count {
            let id = a.order.pop_front().unwrap();
            if a.touches.contains_key(&id) { a.order.push_back(id); }
        }
        Ok(count == 64 && !a.order.is_empty())
    }
    fn remove(
        &self,
        db: &Connection,
        id: &Identity,
        charge: u64,
        reason: &'static str,
    ) -> Result<bool> {
        // The writer serializes all changes to a pathname. A cache hit holds
        // reader until it has registered its pin. Never wait for I/O with it held.
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE key=? AND created=?)",
            params![id.0, id.1],
            |r| r.get::<_, bool>(0),
        )? {
            self.activity.lock().unwrap().invalid.remove(id);
            return Ok(false);
        }
        {
            let _reader = self.reader.lock().unwrap();
            let mut a = self.activity.lock().unwrap();
            if a.pins.contains_key(id) || (reason != INVALID && a.touches.contains_key(id)) {
                return Ok(false);
            }
            a.invalid.insert(id.clone());
        }
        if valid_key(id.0.strip_prefix('r').unwrap_or(&id.0)) {
            let path = self.path(&id.0);
            match fs::remove_file(&path) {
                Ok(()) => sync_dir(path.parent().unwrap())?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        db.execute(
            "DELETE FROM entries WHERE key=? AND created=?",
            params![id.0, id.1],
        )?;
        self.entries.fetch_sub(1, Relaxed);
        self.used.fetch_sub(charge, Relaxed);
        self.count(reason);
        if reason == EVICTED {
            *self
                .counts
                .lock()
                .unwrap()
                .entry("disk_cache_evicted_bytes")
                .or_default() += charge;
        }
        let mut a = self.activity.lock().unwrap();
        a.invalid.remove(id);
        a.touches.remove(id);
        Ok(true)
    }
    fn low(&self) -> u64 {
        self.capacity - self.capacity.div_ceil(5)
    }
    // One bounded batch per writer turn. A pending hit is protected until
    // its new LRU position has been committed. Never hold up a lookup on fsync.
    fn trim(&self, db: &Connection, target: Option<u64>) -> Result<bool> {
        let mut removed = 0;
        let invalid: Vec<_> = self.activity.lock().unwrap().invalid.iter().take(16).cloned().collect();
        for id in invalid {
            let charge = db.query_row("SELECT charge FROM entries WHERE key=? AND created=?",
                params![id.0, id.1], |r| db_bytes(r, 0)).optional()?.unwrap_or(0);
            removed += usize::from(self.remove(db, &id, charge, INVALID)?);
        }
        for reason in [EXPIRED, EVICTED] {
            if (reason == EVICTED && target.is_none()) || removed >= 16 { break; }
            let mut stmt = db.prepare_cached(if reason == EXPIRED {
                "SELECT key,created,charge FROM entries INDEXED BY expiry
                 WHERE expires<=?1 ORDER BY expires,key LIMIT 128"
            } else {
                "SELECT key,created,charge FROM entries INDEXED BY lru
                 WHERE ?1>0 ORDER BY used,key LIMIT 128"
            })?;
            let rows = stmt.query_map([now()], |r| Ok(((r.get(0)?, r.get(1)?), db_bytes(r, 2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for (id, charge) in rows {
                if removed >= 16 || target.is_some_and(|n| self.used.load(Relaxed) <= n) { break; }
                removed += usize::from(self.remove(db, &id, charge, reason)?);
            }
        }
        Ok(removed >= 16)
    }

    pub fn publish(
        self: &Arc<Self>,
        job: Arc<Job>,
        out: &Output,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) {
        let g = out.generation.clone().unwrap();
        let c = self.clone();
        let mime = out.mime.clone();
        let changed = out.changed;
        let size = out.size;
        c.activity.lock().unwrap().saving.insert(g.id());
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            match c.save(&job, &g, &mime, changed, size) {
                Ok(true) => {}
                Ok(false) => c.count("disk_cache_skipped"),
                Err(_) => c.count("disk_cache_errors"),
            }
            c.activity.lock().unwrap().saving.remove(&g.id());
        });
    }
    fn save(&self, j: &Job, g: &Generation, mime: &str, changed: bool, n: u64) -> Result<bool> {
        let db = self.writer.blocking_lock();
        let ctx = &j.ctx;
        let native = ctx.image() && !changed;
        let kind = if native { RECEIPT } else { ctx.kind };
        let path = self.path(&g.key);
        if g.expired() || fs2::available_space(&self.root)? < 16 * GIB {
            return Ok(false);
        }
        let src = j.dir.path.join("out");
        let bytes = if native {
            if j.data.size != n || mime != ctx.mime {
                return Ok(false);
            }
            receipt(ctx, g, &j.data.digest, n)
        } else {
            Vec::new()
        };
        let (size, charge) = if native {
            (bytes.len() as u64, 8192)
        } else {
            let f = open_checked(&src, n)?;
            let charge = (f.metadata()?.blocks() * 512).max(n.div_ceil(4096) * 4096) + 4096;
            if charge > self.low() {
                return Ok(false);
            }
            f.sync_all()?;
            (n, charge)
        };
        if charge > self.low() || bytes.len() > 1024 {
            return Ok(false);
        }
        let t = now();
        self.flush(&db)?;
        let old = db
            .query_row(
                "SELECT created,expires,charge,size,kind,policy,scope,profile,source_mime,changed
               FROM entries WHERE key=?",
                [&g.key],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get::<_, i64>(1)?,
                        db_bytes(r, 2)?,
                        db_bytes(r, 3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, bool>(9)?,
                    ))
                },
            )
            .optional()?;
        if let Some((created, expires, old_charge, len, k, policy, scope, profile, m, ch)) = old {
            let id = (g.key.clone(), created);
            if !native
                && expires > t
                && k == kind
                && policy == ctx.policy()
                && scope == ctx.scope
                && profile == ctx.profile
                && m == ctx.mime
                && (!ctx.image() || ch)
                && !self.activity.lock().unwrap().invalid.contains(&id)
                && open_checked(&path, len).is_ok()
            {
                return Ok(true);
            }
            if !self.remove(
                &db,
                &id,
                old_charge,
                if expires <= t { EXPIRED } else { INVALID },
            )? {
                return Ok(false);
            }
        }
        if self.used.load(Relaxed) + charge > self.capacity {
            self.reclaim.store(true, Relaxed);
            self.wake.notify_one();
            self.trim(&db, Some(self.low().saturating_sub(charge)))?;
            if self.used.load(Relaxed) + charge > self.capacity { return Ok(false); }
        }
        if g.created + self.ttl <= now() || fs2::available_space(&self.root)? < 16 * GIB {
            return Ok(false);
        }
        let dir = path.parent().unwrap();
        if !dir.try_exists()? {
            config::private_dir(dir)?;
            sync_dir(&self.root)?
        }
        if !dir.symlink_metadata()?.is_dir() {
            return Ok(false);
        }
        // Commit the charge before linking. A crash leaves at most a detectable missing file.
        db.execute(
            "INSERT INTO entries(key,scope,profile,source_mime,mime,size,charge,expires,
                                 used,policy,created,kind,changed) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![g.key, ctx.scope, ctx.profile, ctx.mime, mime, size as i64, charge as i64,
                    g.created + self.ttl, now(), ctx.policy(), g.created, kind, changed],
        )?;
        self.used.fetch_add(charge, Relaxed);
        self.entries.fetch_add(1, Relaxed);
        let write = || -> io::Result<()> {
            if native {
                let mut f = File::create_new(&path)?;
                f.write_all(&bytes)?;
                f.sync_all()?
            } else {
                fs::hard_link(&src, &path)?
            }
            sync_dir(dir)
        };
        if let Err(e) = write() {
            self.remove(&db, &g.id(), charge, INVALID)?;
            return Err(e.into());
        }
        self.count("disk_cache_writes");
        Ok(true)
    }
    fn maintain(&self) -> Result<bool> {
        // Only background publishers and this single cleaner queue for the FIFO writer.
        let db = self.writer.blocking_lock();
        let pending = self.flush(&db)?;
        if self.used.load(Relaxed) > self.capacity { self.reclaim.store(true, Relaxed); }
        let target = self.reclaim.load(Relaxed).then(|| self.low());
        let more = self.trim(&db, target)?;
        if self.used.load(Relaxed) <= self.low() { self.reclaim.store(false, Relaxed); }
        Ok(more || pending)
    }
    pub async fn maintenance(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        loop {
            let c = self.clone();
            let delay = match tokio::task::spawn_blocking(move || c.maintain()).await {
                Ok(Ok(true)) => Duration::from_millis(10),
                Ok(Ok(false)) => Duration::from_secs(1),
                _ => { self.count("disk_cache_errors"); Duration::from_secs(1) }
            };
            if *shutdown.borrow() { break; }
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = self.wake.notified() => {},
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }
    pub async fn close(&self) {
        let _all = self.lookups.acquire_many(64).await;
        let db = self.writer.lock().await;
        loop {
            match self.flush(&db) {
                Ok(true) => continue,
                Ok(false) => break,
                Err(_) => { self.count("disk_cache_errors"); break; }
            }
        }
    }
}
fn sync_dir(dir: &Path) -> io::Result<()> {
    match File::open(dir)?.sync_all() {
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP)) => Ok(()),
        v => v,
    }
}
