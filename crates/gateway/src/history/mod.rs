//! Tenant-scoped Responses history. Blocking workers handle disk access.
use crate::error::{ApiError, invalid};
use fs2::FileExt;
use hmac::{Hmac, Mac};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::Sha256;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, Semaphore};
pub(crate) mod conversation_retry;
mod conversations;
mod retention;
pub mod events;
pub mod unix;
pub const DEFAULT_CAPACITY: u64 = 36 << 30;
pub const MAINTENANCE_IDLE: Duration = Duration::from_secs(1);
pub const MAINTENANCE_STEP: Duration = Duration::from_millis(10);
pub const MAX_HISTORY: usize = 128 * 1024 * 1024;

// Keep the transport ceiling identical on both ends of the authority socket.
// Each process reads its settings once, on first use.
pub struct HistoryLimits {
    pub bytes: usize,
    pub turns: usize,
    pub prepare: u64,
    pub nonstream: u64,
    pub stream: u64,
}
pub fn limits() -> &'static HistoryLimits {
    static LIMITS: std::sync::OnceLock<HistoryLimits> = std::sync::OnceLock::new();
    LIMITS.get_or_init(|| {
        fn get(key: &str, default: usize, max: usize) -> usize {
            std::env::var(key).ok().and_then(|s| s.parse().ok())
                .filter(|n| (1..=max).contains(n)).unwrap_or(default)
        }
        HistoryLimits {
            bytes: get("SHIM_HISTORY_SESSION_MIB", 128, 128) << 20,
            turns: get("SHIM_HISTORY_SESSION_TURNS", 8192, 65536),
            prepare: get("SHIM_CONVERSATION_PREPARE_SECONDS", 180, 1800) as u64,
            nonstream: get("SHIM_CONVERSATION_NONSTREAM_SECONDS", 600, 1800) as u64,
            stream: get("SHIM_CONVERSATION_STREAM_SECONDS", 1800, 1800) as u64,
        }
    })
}
pub const PEER_PATH: &str = "/_shim/internal/response-history/v1";
type Result<T> = std::result::Result<T, ApiError>;
// Collapse opaque I/O, transport and serialization failures at the history boundary.
// Classified errors (quota, conflict, missing IDs) retain their own status.
trait HistoryResult<T> {
    fn or_unavailable(self) -> Result<T>;
}
impl<T, E> HistoryResult<T> for std::result::Result<T, E> {
    fn or_unavailable(self) -> Result<T> {
        self.map_err(|_| unavailable())
    }
}

pub fn unavailable() -> ApiError {
    ApiError::new(
        503,
        "history_unavailable",
        "The response history owner is temporarily unavailable.",
    )
}
pub fn missing() -> ApiError {
    ApiError::new(404, "response_not_found", "The previous response is unavailable. To start a new conversation, omit previous_response_id and send the full conversation in input, including any tool calls and results.").at("previous_response_id")
}
pub fn too_large() -> ApiError {
    ApiError::new(
        413,
        "history_too_large",
        "The conversation exceeds the response history size limit.",
    )
    .at("input")
}
fn full() -> ApiError {
    ApiError::new(
        507,
        "history_full",
        "The conversation storage shard is full.",
    )
}
impl From<rusqlite::Error> for ApiError {
    fn from(error: rusqlite::Error) -> Self {
        match error {
            rusqlite::Error::SqliteFailure(e, _) if e.code == rusqlite::ErrorCode::DiskFull => {
                full()
            }
            _ => unavailable(),
        }
    }
}
fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
pub fn valid_node(node: &str) -> bool {
    !node.is_empty()
        && node.len() <= 16
        && node
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}
pub fn is_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
pub fn parse_id(id: &str) -> Option<(&str, &str)> {
    let mut p = id.strip_prefix("resp_shim_")?.split('_');
    let node = p.next()?;
    let root = p.next()?;
    let turn = p.next()?;
    (p.next().is_none() && valid_node(node) && is_hex(root, 32) && is_hex(turn, 32))
        .then_some((node, root))
}
fn make_id(node: &str, root: &str) -> String {
    format!("resp_shim_{node}_{root}_{}", uuid::Uuid::new_v4().simple())
}
// Python peer/schema compatibility: ensure_ascii=True and compact separators.
pub fn encode(value: &Value) -> Vec<u8> {
    let mut out = String::new();
    for ch in serde_json::to_string(value).expect("JSON value").chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            for unit in ch.encode_utf16(&mut [0; 2]) {
                use std::fmt::Write;
                write!(&mut out, "\\u{unit:04x}").unwrap();
            }
        }
    }
    out.into_bytes()
}
fn digest(key: &[u8], label: &[u8], value: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(label);
    mac.update(b"\0");
    mac.update(value);
    hex::encode(mac.finalize().into_bytes())
}
fn verify(key: &[u8], label: &[u8], value: &[u8], tag: &str) -> bool {
    let Ok(tag) = hex::decode(tag) else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(label);
    mac.update(b"\0");
    mac.update(value);
    mac.verify_slice(&tag).is_ok()
}

pub struct LocalHistory {
    db: Connection,
    lock: File,
    directory: PathBuf,
    retention: retention::Policy,
    exclusive: bool,
}
impl LocalHistory {
    // Retain the public constructor for existing embedders; roots now use capacity retention.
    pub fn open(path: &Path, capacity: u64, _legacy_ttl: f64) -> Result<Self> {
        Self::open_inner(path, capacity, false, true)
    }
    fn open_inner(
        path: &Path,
        capacity: u64,
        exclusive: bool,
        create: bool,
    ) -> Result<Self> {
        if !exclusive {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .or_unavailable()?;
        }
        // The deployment owns mode 0700; refuse an existing shared/symlink directory.
        let meta = std::fs::symlink_metadata(path).or_unavailable()?;
        if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
            return Err(unavailable());
        }
        let open = |name: &str| {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(create)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | if exclusive { libc::O_NONBLOCK } else { 0 })
                .open(path.join(name))
                .or_unavailable()?;
            if exclusive {
                let meta = file.metadata().or_unavailable()?;
                if !meta.is_file()
                    || meta.nlink() != 1
                    || meta.mode() & 0o077 != 0
                    || meta.uid() != unsafe { libc::geteuid() }
                {
                    return Err(unavailable());
                }
            }
            Ok(file)
        };
        let lock = open("responses.lock")?;
        if exclusive {
            FileExt::try_lock_exclusive(&lock).or_unavailable()?;
        } else {
            lock.lock_exclusive().or_unavailable()?;
        }
        let db_file = open("responses.sqlite3")?;
        if db_file.metadata().or_unavailable()?.permissions().mode() & 0o077 != 0 {
            return Err(unavailable());
        }
        let db = if exclusive {
            Connection::open_with_flags(
                path.join("responses.sqlite3"),
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
        } else {
            Connection::open(path.join("responses.sqlite3"))
        }?;
        db.execute_batch("PRAGMA page_size=4096; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
        // Setting page_size does not resize an existing database.
        let size: u32 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let pages = (capacity - capacity.saturating_div(8).min(1024 * 1024 * 1024)) / u64::from(size);
        if pages < 16 {
            return Err(unavailable());
        }
        let actual: i64 =
            db.query_row(&format!("PRAGMA max_page_count={pages}"), [], |r| r.get(0))?;
        if actual != pages as i64 {
            return Err(unavailable());
        }
        if exclusive && !create {
            // Check the existing schema before serving IDs issued by an earlier process.
            db.prepare("SELECT root,scope,model,expires,bytes FROM sessions WHERE 0")?;
            db.prepare("SELECT id,root,parent,input,output FROM turns WHERE 0")?;
        }
        db.execute_batch("CREATE TABLE IF NOT EXISTS sessions(root TEXT PRIMARY KEY,scope TEXT NOT NULL,model TEXT NOT NULL,expires REAL NOT NULL,bytes INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS session_expiry ON sessions(expires);
            CREATE TABLE IF NOT EXISTS turns(id TEXT PRIMARY KEY,root TEXT NOT NULL REFERENCES sessions(root) ON DELETE CASCADE,parent TEXT,input BLOB NOT NULL,output BLOB NOT NULL);
            CREATE INDEX IF NOT EXISTS turns_root ON turns(root);")?;
        if exclusive || cfg!(test) {
            conversations::init(&db)?;
            conversation_retry::init(&db)?;
        }
        retention::adopt_live_roots(&db)?;
        if !exclusive {
            FileExt::unlock(&lock).or_unavailable()?;
        }
        Ok(Self {
            db,
            lock,
            directory: path.to_owned(),
            retention: retention::Policy::default(),
            exclusive,
        })
    }
    pub fn dispatch(&mut self, op: &str, args: &[Value]) -> Result<Value> {
        if op == "cleanup" {
            if !self.exclusive && FileExt::try_lock_exclusive(&self.lock).is_err() {
                return Ok(Value::Bool(true)); // another gateway has foreground work
            }
            let result = self.maintain();
            if !self.exclusive { FileExt::unlock(&self.lock).or_unavailable()?; }
            return result.map(Value::Bool);
        }
        self.locked(|local| local.operation(op, args))
    }
    fn locked<T>(&mut self, run: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.exclusive { return run(self); }
        self.lock.lock_exclusive().or_unavailable()?;
        let result = run(self);
        let unlock = FileExt::unlock(&self.lock).or_unavailable();
        result.and_then(|v| unlock.map(|_| v))
    }
    fn operation(&mut self, op: &str, args: &[Value]) -> Result<Value> {
        if args.len() < 3 {
            return Err(missing());
        }
        let id = args[0].as_str().ok_or_else(missing)?;
        let (_, root) = parse_id(id).ok_or_else(missing)?;
        let scope = args[1].as_str().ok_or_else(missing)?;
        let model = args[2].as_str().ok_or_else(missing)?;
        match op {
            "room" => Ok(json!(retention::can_allocate(&self.db)?)),
            "read" => {
                let found = self
                    .db
                    .query_row(
                        "SELECT 1 FROM sessions WHERE root=? AND scope=? AND model=? AND expires>?",
                        params![root, scope, model, now()],
                        |r| r.get::<_, u8>(0),
                    )
                    .optional()?;
                if found.is_none() {
                    return Err(missing());
                }
                let mut current = Some(id.to_owned());
                let mut suffix = Vec::new();
                let mut size = 0;
                while let Some(id) = current {
                    let row = self
                        .db
                        .query_row(
                            "SELECT parent,input,output FROM turns WHERE id=? AND root=?",
                            params![id, root],
                            |r| {
                                Ok((
                                    r.get::<_, Option<String>>(0)?,
                                    r.get::<_, Vec<u8>>(1)?,
                                    r.get::<_, Vec<u8>>(2)?,
                                ))
                            },
                        )
                        .optional()?
                        .ok_or_else(missing)?;
                    size += row.1.len() + row.2.len();
                    if size > limits().bytes || suffix.len() >= limits().turns {
                        return Err(too_large());
                    }
                    current = row.0;
                    suffix.push((row.1, row.2));
                }
                let mut all = Vec::new();
                for (input, output) in suffix.into_iter().rev() {
                    for part in [input, output] {
                        all.extend(serde_json::from_slice::<Vec<Value>>(&part).or_unavailable()?);
                    }
                }
                // Refresh only after validating the requested turn and all its ancestors.
                self.db.execute(
                    "UPDATE sessions SET expires=? WHERE root=?",
                    params![retention::stamp(), root],
                )?;
                Ok(Value::Array(all))
            }
            "write" => {
                if args.len() != 6 || !args[4].is_array() || !args[5].is_array() {
                    return Err(unavailable());
                }
                let parent = args[3].as_str();
                if !args[3].is_null() && parent.is_none()
                    || parent.is_some_and(|p| parse_id(p).map(|(_, r)| r) != Some(root))
                {
                    return Err(missing());
                }
                let input = encode(&args[4]);
                let output = encode(&args[5]);
                let size = input.len() + output.len();
                if size > limits().bytes {
                    return Err(too_large());
                }
                let tx = self.db.transaction()?;
                let wall = now();
                if let Some(parent) = parent {
                    let bytes = tx.query_row(
                        "SELECT bytes FROM sessions JOIN turns USING(root)
                         WHERE root=? AND scope=? AND model=? AND expires>? AND id=?",
                        params![root, scope, model, wall, parent],
                        |r| r.get::<_, i64>(0),
                    ).optional()?.ok_or_else(missing)?;
                    if bytes + size as i64 > limits().bytes as i64 {
                        return Err(too_large());
                    }
                }
                let used = retention::stamp();
                if parent.is_some() {
                    tx.execute(
                        "UPDATE sessions SET expires=?,bytes=bytes+? WHERE root=?",
                        params![used, size as i64, root],
                    )?;
                } else {
                    tx.execute(
                        "INSERT INTO sessions VALUES(?,?,?,?,?)",
                        params![root, scope, model, used, size as i64],
                    )?;
                }
                tx.execute(
                    "INSERT INTO turns VALUES(?,?,?,?,?)",
                    params![id, root, parent, input, output],
                )?;
                tx.commit()?;
                Ok(Value::Null)
            }
            _ => Err(unavailable()),
        }
    }
}

enum Storage {
    Inline(Arc<Mutex<LocalHistory>>),
    Unix(unix::Client),
}

pub struct Cluster {
    local: Storage,
    pub node: String,
    pub peer_node: Option<String>,
    peer_url: Option<String>,
    key: Vec<u8>,
    identity_key: Option<Vec<u8>>,
    prefer_local: bool,
    strict_local: bool,
    client: reqwest::Client,
    pub peer_slots: Arc<Semaphore>,
}
impl Cluster {
    fn validate_config(
        node: &str,
        key: &[u8],
        peer_node: Option<&str>,
        peer_url: Option<&str>,
    ) -> Result<()> {
        if !valid_node(node)
            || !(32..=4096).contains(&key.len())
            || peer_node.is_some() != peer_url.is_some()
            || peer_node.is_some_and(|p| !valid_node(p) || p == node)
        {
            return Err(unavailable());
        }
        if let Some(url) = peer_url {
            let parsed = url::Url::parse(url).or_unavailable()?;
            let loopback = parsed
                .host_str()
                .and_then(|h| h.parse::<std::net::IpAddr>().ok())
                .is_some_and(|ip| ip.is_loopback());
            if parsed.host().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
                || parsed.query().is_some()
                || parsed.fragment().is_some()
                || !matches!(parsed.path(), "" | "/")
                || !(parsed.scheme() == "https" || parsed.scheme() == "http" && loopback)
            {
                return Err(unavailable());
            }
        }
        Ok(())
    }
    pub fn contract_scope(&self, binding_scope: &str) -> String {
        digest(&self.key, b"contract-binding/v1", binding_scope.as_bytes())
    }
    pub fn signed_contract_scope(
        &self,
        binding_scope: &str,
        headers: &http::HeaderMap,
    ) -> Result<String> {
        // In signed-edge mode only the verified edge identity can select history.
        if self.identity_key.is_none() {
            return Err(unavailable());
        }
        let caller_scope = self.scope(headers)?;
        Ok(digest(
            &self.key,
            b"contract-caller/v1",
            &encode(&json!([binding_scope, caller_scope])),
        ))
    }
    pub async fn new(
        directory: PathBuf,
        node: String,
        key: Vec<u8>,
        identity_key: Option<Vec<u8>>,
        peer_node: Option<String>,
        peer_url: Option<String>,
        client: reqwest::Client,
        capacity: u64,
        prefer_local: bool,
    ) -> Result<Arc<Self>> {
        Self::validate_config(&node, &key, peer_node.as_deref(), peer_url.as_deref())?;
        let local =
            tokio::task::spawn_blocking(move || LocalHistory::open_inner(&directory, capacity, false, true))
                .await
                .or_unavailable()??;
        Ok(Arc::new(Self {
            local: Storage::Inline(Arc::new(Mutex::new(local))),
            node,
            peer_node,
            peer_url: peer_url.map(|v| v.trim_end_matches('/').to_owned()),
            key,
            identity_key,
            prefer_local,
            strict_local: false,
            client,
            peer_slots: Arc::new(Semaphore::new(4)),
        }))
    }
    /// Uses only the socket for local storage. Explicitly routed peer IDs retain their owner.
    pub async fn new_unix(
        socket: PathBuf,
        node: String,
        key: Vec<u8>,
        identity_key: Option<Vec<u8>>,
        peer_node: Option<String>,
        peer_url: Option<String>,
        client: reqwest::Client,
        prefer_local: bool,
        strict_local: bool,
    ) -> Result<Arc<Self>> {
        Self::validate_config(&node, &key, peer_node.as_deref(), peer_url.as_deref())?;
        if !socket.is_absolute() || strict_local && peer_node.is_some() {
            return Err(unavailable());
        }
        let mut unix = unix::Client::new(socket, node.clone(), &key, identity_key.as_deref())?;
        unix.call("hello", vec![]).await?;
        if strict_local {
            unix.conversations = unix.call("conv_cap", vec![]).await.is_ok_and(|v| v == 1);
        }
        Ok(Arc::new(Self {
            local: Storage::Unix(unix),
            node,
            peer_node,
            peer_url: peer_url.map(|v| v.trim_end_matches('/').to_owned()),
            key,
            identity_key,
            prefer_local,
            strict_local,
            client,
            peer_slots: Arc::new(Semaphore::new(4)),
        }))
    }
    pub fn with_strict_local(mut self: Arc<Self>, enabled: bool) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("new cluster must be unshared")
            .strict_local = enabled;
        self
    }
    pub fn scope(&self, headers: &http::HeaderMap) -> Result<String> {
        let denied = || {
            ApiError::new(
                401,
                "history_identity_required",
                "A verified tenant is required for response history.",
            )
        };
        let one = |name: &str| crate::protocol::headers::single(headers, name);
        if let Some(key) = &self.identity_key {
            let tenant = one("x-shim-history-tenant").ok_or_else(denied)?;
            let proof = one("x-shim-history-proof").ok_or_else(denied)?;
            if tenant.is_empty()
                || tenant.len() > 128
                || !tenant
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
                || !verify(key, b"shim-history-tenant/v1", tenant.as_bytes(), proof)
            {
                return Err(denied());
            }
            Ok(digest(&self.key, b"tenant/v1", tenant.as_bytes()))
        } else {
            let auth = one("authorization").ok_or_else(denied)?;
            let (scheme, token) = auth.split_once(' ').ok_or_else(denied)?;
            if !scheme.eq_ignore_ascii_case("bearer")
                || !(16..=4096).contains(&token.len())
                || !token.bytes().all(|b| (33..=126).contains(&b))
            {
                return Err(denied());
            }
            Ok(digest(&self.key, b"bearer/v1", token.as_bytes()))
        }
    }
    pub async fn local_call(&self, op: &str, args: Vec<Value>) -> Result<Value> {
        let local = match &self.local {
            Storage::Unix(client) => return client.call(op, args).await,
            Storage::Inline(_) if unix::is_reasoning(op) => return Err(unavailable()),
            Storage::Inline(local) => local.clone(),
        };
        let op = op.to_owned();
        let mut local = local.lock_owned().await;
        tokio::task::spawn_blocking(move || local.dispatch(&op, &args))
            .await
            .or_unavailable()?
    }
    pub async fn maintain_inline(&self) -> Duration {
        let Storage::Inline(local) = &self.local else { return MAINTENANCE_IDLE };
        let mut local = local.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || local.maintenance_delay())
            .await.unwrap_or(MAINTENANCE_IDLE)
    }
    #[cfg(test)]
    async fn with_local<T: Send + 'static>(
        &self,
        run: impl FnOnce(&mut LocalHistory) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let Storage::Inline(local) = &self.local else { return Err(unavailable()); };
        let local = local.clone();
        tokio::task::spawn_blocking(move || local.blocking_lock().locked(run))
            .await
            .or_unavailable()?
    }
    pub async fn call(&self, op: &str, args: Vec<Value>) -> Result<Value> {
        if unix::is_reasoning(op) {
            return Err(unavailable());
        }
        let id = args.first().and_then(Value::as_str).ok_or_else(missing)?;
        let (owner, _) = parse_id(id).ok_or_else(missing)?;
        // On a single writer, an imported ID still embeds its original
        // owner. Storage looks up the exact turn ID and verified scope.
        if owner == self.node || self.strict_local {
            return self.local_call(op, args).await;
        }
        if self.peer_node.as_deref() != Some(owner) {
            return Err(missing());
        }
        let mut value = vec![json!(op)];
        value.extend(args);
        let payload = encode(&Value::Array(value));
        if payload.len() > MAX_HISTORY + 8192 {
            return Err(too_large());
        }
        let stamp = (now() as u64).to_string();
        let tag = digest(&self.key, format!("peer/v1:{stamp}").as_bytes(), &payload);
        let mut res = self
            .client
            .post(format!(
                "{}{PEER_PATH}",
                self.peer_url.as_deref().ok_or_else(missing)?
            ))
            .timeout(Duration::from_secs(12))
            .header("x-shim-history-peer", tag)
            .header("x-shim-history-time", stamp)
            .header("content-type", "application/json")
            .body(payload)
            .send()
            .await
            .or_unavailable()?;
        match res.status().as_u16() {
            200 => (),
            404 => return Err(missing()),
            413 => return Err(too_large()),
            507 => return Err(full()),
            _ => return Err(unavailable()),
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await.or_unavailable()? {
            if bytes.len() + chunk.len() > MAX_HISTORY + 8192 {
                return Err(unavailable());
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).or_unavailable()
    }
    pub async fn allocate(
        &self,
        previous: Option<&str>,
        scope: &str,
        model: &str,
    ) -> Result<String> {
        if let Some(previous) = previous {
            let (owner, root) = parse_id(previous).ok_or_else(missing)?;
            if !self.strict_local && owner != self.node && self.peer_node.as_deref() != Some(owner)
            {
                return Err(missing());
            }
            return Ok(make_id(owner, root));
        }
        let root = uuid::Uuid::new_v4().simple().to_string();
        if self.strict_local {
            let id = make_id(&self.node, &root);
            if self
                .local_call("room", vec![json!(id), json!(scope), json!(model)])
                .await?
                != true
            {
                return Err(full());
            }
            return Ok(id);
        }
        let mut nodes = vec![self.node.as_str()];
        if let Some(peer) = &self.peer_node {
            nodes.push(peer)
        }
        nodes.sort();
        let owner = if self.prefer_local {
            self.node.as_str()
        } else {
            nodes[(u128::from_str_radix(&root, 16).unwrap() % nodes.len() as u128) as usize]
        };
        let value = make_id(owner, &root);
        if matches!(self.local, Storage::Unix(_)) {
            if self
                .call("room", vec![json!(value), json!(scope), json!(model)])
                .await?
                != true
            {
                return Err(full());
            }
            return Ok(value);
        }
        if let Some(peer) = &self.peer_node {
            let alternate = make_id(if owner == self.node { peer } else { &self.node }, &root);
            for candidate in [&value, &alternate] {
                if let Ok(Ok(Value::Bool(true))) = tokio::time::timeout(
                    Duration::from_secs(1),
                    self.call("room", vec![json!(candidate), json!(scope), json!(model)]),
                )
                .await
                {
                    return Ok(candidate.clone());
                }
            }
        }
        Ok(value)
    }
    pub async fn peer_request(&self, headers: &http::HeaderMap, payload: &[u8]) -> Result<Value> {
        if self.peer_node.is_none() {
            return Err(missing());
        }
        let one = |name: &str| crate::protocol::headers::single(headers, name);
        let stamp = one("x-shim-history-time").unwrap_or("");
        let tag = one("x-shim-history-peer").unwrap_or("");
        if stamp.is_empty()
            || stamp.len() > 12
            || !stamp.bytes().all(|b| b.is_ascii_digit())
            || stamp.parse::<f64>().is_err()
            || (stamp.parse::<f64>().unwrap_or(0.) - now()).abs() > 30.
            || one("content-encoding").unwrap_or("identity") != "identity"
            || !is_hex(tag, 64)
            || !verify(
                &self.key,
                format!("peer/v1:{stamp}").as_bytes(),
                payload,
                tag,
            )
        {
            return Err(missing());
        }
        if payload.len() > MAX_HISTORY + 8192 {
            return Err(too_large());
        }
        let values: Vec<Value> = serde_json::from_slice(payload)
            .map_err(|_| ApiError::invalid("", "Invalid peer payload."))?;
        if values.len() < 4 {
            return invalid("", "Invalid peer payload.");
        }
        let op = values[0].as_str().unwrap_or("");
        let id = values[1].as_str().unwrap_or("");
        let (owner, root) = parse_id(id).ok_or_else(missing)?;
        if owner != self.node
            || !values[2].as_str().is_some_and(|v| is_hex(v, 64))
            || !values[3]
                .as_str()
                .is_some_and(|v| !v.is_empty() && v.chars().count() <= 256)
            || !(matches!(op, "room" | "read") && values.len() == 4
                || op == "write" && values.len() == 7)
        {
            return invalid("", "Invalid peer payload.");
        }
        if op == "write"
            && ((!values[4].is_null()
                && !values[4]
                    .as_str()
                    .is_some_and(|s| parse_id(s) == Some((owner, root))))
                || !values[5].is_array()
                || !values[6].is_array())
        {
            return invalid("", "Invalid peer payload.");
        }
        self.local_call(op, values[1..].to_vec()).await
    }
}

pub struct Turn {
    pub cluster: Arc<Cluster>,
    pub id: String,
    pub previous: Option<String>,
    storage: TurnStorage,
    pub store: bool,
}
enum TurnStorage {
    Legacy {
        scope: String,
        model: String,
        items: Value,
    },
    Conversation(Arc<conversations::PendingTurn>),
}

fn request_store(body: &Value) -> Result<bool> {
    body.get("store")
        .map_or(Some(true), Value::as_bool)
        .ok_or_else(|| ApiError::invalid("store", "Expected a boolean."))
}

fn request_items(body: &Value) -> Result<Vec<Value>> {
    match body.get("input") {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::String(s)) => Ok(vec![json!({"role":"user","content":s})]),
        Some(Value::Array(a)) => Ok(a.clone()),
        _ => invalid("input", "Expected a string or an array."),
    }
}

fn unsupported_history_field(field: &str) -> ApiError {
    let mut e = ApiError::invalid(field, "This parameter is not supported with Shim history.");
    e.code = "unsupported_parameter".into();
    e
}

impl Turn {
    pub async fn prepare(
        cluster: Arc<Cluster>,
        body: &mut Value,
        model: &str,
        headers: &http::HeaderMap,
        trusted_scope: Option<&str>,
    ) -> Result<Option<Self>> {
        let store = request_store(body)?;
        let previous = match body.get("previous_response_id").filter(|v| !v.is_null()) {
            Some(v) => Some(
                v.as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ApiError::invalid(
                            "previous_response_id",
                            "Expected a non-empty response ID.",
                        )
                    })?
                    .to_owned(),
            ),
            None => None,
        };
        if body.get("conversation").is_some_and(|v| !v.is_null()) {
            return Err(unsupported_history_field("conversation"));
        }
        if !store && previous.is_none() {
            return Ok(None);
        }
        for field in ["background", "previous_input_messages", "prompt"] {
            if body.get(field).is_some_and(|v| {
                !v.is_null()
                    && !(field == "background" && v == false)
                    && !(field == "previous_input_messages"
                        && v.as_array().is_some_and(Vec::is_empty))
            }) {
                return Err(unsupported_history_field(field));
            }
        }
        body.as_object_mut()
            .ok_or_else(|| ApiError::invalid("", "Request body must be an object."))?
            .remove("previous_input_messages");
        let scope = if let Some(scope) = trusted_scope {
            if !is_hex(scope, 64) {
                return Err(unavailable());
            }
            scope.to_owned()
        } else {
            cluster.scope(headers)?
        };
        let items = request_items(body)?;
        let id = cluster.allocate(previous.as_deref(), &scope, model).await?;
        let mut past = if let Some(previous) = &previous {
            cluster
                .call("read", vec![json!(previous), json!(scope), json!(model)])
                .await?
        } else {
            json!([])
        };
        past.as_array_mut()
            .ok_or_else(unavailable)?
            .extend(items.iter().cloned());
        if encode(&past).len() > limits().bytes {
            return Err(too_large());
        }
        body["input"] = past;
        body.as_object_mut().unwrap().remove("previous_response_id");
        body["store"] = json!(false);
        Ok(Some(Self {
            cluster,
            id,
            previous,
            storage: TurnStorage::Legacy {
                scope,
                model: model.to_owned(),
                items: Value::Array(items),
            },
            store,
        }))
    }
    // Blocking serialization can outlive its HTTP waiter. Hold the admitted
    // conversation snapshot until that task has released the expanded input.
    pub(crate) fn serialization_guard(&self) -> Option<impl Send + use<>> {
        match &self.storage {
            TurnStorage::Conversation(pending) => Some(Arc::clone(pending)),
            TurnStorage::Legacy { .. } => None,
        }
    }
    pub fn project(&self, response: &mut Value) -> Result<()> {
        if !response.is_object() {
            return Err(unavailable());
        }
        response["id"] = json!(self.id);
        response["previous_response_id"] = json!(self.previous);
        response["store"] = json!(self.store);
        if let TurnStorage::Conversation(pending) = &self.storage {
            response["conversation"] = json!({"id":pending.conversation_id()});
        }
        Ok(())
    }
    pub(crate) fn is_conversation(&self) -> bool {
        matches!(&self.storage, TurnStorage::Conversation(_))
    }
    pub async fn persist(&self, response: &Value) -> Result<()> {
        if self.is_conversation() && matches!(&self.cluster.local, Storage::Unix(_))
            && (response["usage"]["input_tokens"].as_u64().is_none()
                || response["usage"]["output_tokens"].as_u64().is_none())
        {
            return Err(ApiError::backend());
        }
        // A token-budget terminal response is a valid history turn. It is
        // distinct from a failed/cancelled/truncated transport stream.
        if !matches!(response["status"].as_str(), Some("completed" | "incomplete")) {
            return Ok(());
        }
        if !self.store && matches!(&self.storage, TurnStorage::Legacy { .. }) {
            return Ok(());
        }
        let output = response
            .get("output")
            .filter(|v| v.is_array())
            .ok_or_else(unavailable)?;
        match &self.storage {
            TurnStorage::Legacy { scope, model, items } => {
                let output = crate::protocol::reasoning_tokens::stored_output(output);
                self.cluster
                    .call(
                        "write",
                        vec![
                            json!(self.id),
                            json!(scope),
                            json!(model),
                            json!(self.previous),
                            items.clone(),
                            output,
                        ],
                    )
                    .await?;
            }
            // A conversation opts into item persistence independently of store.
            TurnStorage::Conversation(pending) => {
                self.cluster.append_conversation(pending.clone(), output).await?;
            }
        }
        Ok(())
    }
}
