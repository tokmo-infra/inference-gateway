//! Local Responses history authority. Ingress still authenticates callers and derives scopes.
use super::{
    HistoryResult, LocalHistory, MAX_HISTORY, Result, conversations, digest, full, is_hex, missing,
    parse_id, too_large, unavailable, valid_node, verify,
};
use crate::wg_history_domain::Domain;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{Mutex, Semaphore},
    task::JoinSet,
    time::timeout,
};

mod reasoning;
use reasoning::Hints;

type StartupError = Box<dyn std::error::Error + Send + Sync>;
const MAGIC: [u8; 4] = *b"THA1";
const TIMEOUT: Duration = Duration::from_secs(12);
const LIMIT: usize = MAX_HISTORY + 8192;
const SLOTS: usize = 4;
// Each gateway uses at most half the local index slots during blue/green overlap.
const HINT_SLOTS: usize = 8;
const HINT_TIMEOUT: Duration = Duration::from_millis(100);
const HINT_LIMIT: usize = 32 * 1024;
const CONVERSATION_INPUT: usize = MAX_HISTORY + 8192;
pub(super) const CONVERSATION_TRANSCRIPT: usize = MAX_HISTORY;
const CONVERSATION_REPLAY: usize = CONVERSATION_TRANSCRIPT + 8192;
const CONVERSATION_OUTPUT: usize = 16 * 1024 * 1024;
const CONVERSATION_SLOTS: usize = 8;
const CONVERSATION_LEASE: Duration = Duration::from_secs(1830);
const SEAL: &str = ".history-authority-v1";

pub(super) fn is_reasoning(op: &str) -> bool {
    matches!(op, "reasoning_cap" | "reasoning_get" | "reasoning_put")
}

/// CreateNew never adopts a directory. Existing requires the original history DB and seal.
#[derive(Clone, Copy)]
pub enum Init {
    CreateNew,
    Existing,
}

pub struct Config {
    pub socket: PathBuf,
    pub directory: PathBuf,
    pub owner: String,
    pub key: Vec<u8>,
    pub identity_key: Option<Vec<u8>>,
    pub capacity: u64,
    pub init: Init,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    op: String,
    args: Vec<Value>,
}
#[derive(Deserialize, Serialize)]
enum Response {
    Ok(Value),
    Error(u16),
    ConversationError(u16, String, String),
}

fn conversation_result(reply: Response) -> Result<Value> {
    match reply {
        Response::Ok(value) => Ok(value),
        Response::ConversationError(404, _, _) => Err(conversations::not_found()),
        Response::ConversationError(409, code, message) => Err(crate::error::ApiError {
            status: 409,
            code: match code.as_str() {
                "conversation_busy" => "conversation_busy",
                "idempotency_conflict" => "idempotency_conflict",
                _ => "conversation_conflict",
            }.into(),
            message,
            param: None,
        }),
        Response::Error(413) | Response::ConversationError(413, _, _) => Err(too_large()),
        Response::Error(507) | Response::ConversationError(507, _, _) => Err(full()),
        _ => Err(unavailable()),
    }
}

struct Auth(String);
impl Auth {
    fn new(owner: &str, key: &[u8], identity: Option<&[u8]>) -> Result<Self> {
        let valid_key = |k: &[u8]| (32..=4096).contains(&k.len());
        if !valid_node(owner) || !valid_key(key) || identity.is_some_and(|k| !valid_key(k)) {
            return Err(unavailable());
        }
        let identity = identity.map_or_else(
            || "bearer".to_owned(),
            |k| digest(k, b"uds-identity/v1", owner.as_bytes()),
        );
        let binding = format!("{owner}\0{identity}");
        Ok(Self(digest(key, b"uds-authority/v1", binding.as_bytes())))
    }
    fn sign(&self, label: &[u8], data: &[u8]) -> String {
        digest(self.0.as_bytes(), label, data)
    }
    fn check(&self, label: &[u8], data: &[u8], tag: &[u8]) -> bool {
        std::str::from_utf8(tag)
            .is_ok_and(|tag| is_hex(tag, 64) && verify(self.0.as_bytes(), label, data, tag))
    }
    async fn authenticate_client(&self, io: &mut UnixStream) -> io::Result<()> {
        let mut magic = [0; 4];
        io.read_exact(&mut magic).await?;
        if magic != MAGIC {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut challenge = [0; 32];
        io.read_exact(&mut challenge[..16]).await?;
        challenge[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        io.write_all(&challenge[16..]).await?;
        io.write_all(self.sign(b"uds-server/v1", &challenge).as_bytes())
            .await?;
        let mut proof = [0; 64];
        io.read_exact(&mut proof).await?;
        if !self.check(b"uds-client/v1", &challenge, &proof) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }
    async fn authenticate_server(&self, io: &mut UnixStream) -> io::Result<()> {
        let mut challenge = [0; 32];
        challenge[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        io.write_all(&MAGIC).await?;
        io.write_all(&challenge[..16]).await?;
        io.read_exact(&mut challenge[16..]).await?;
        let mut proof = [0; 64];
        io.read_exact(&mut proof).await?;
        if !self.check(b"uds-server/v1", &challenge, &proof) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        io.write_all(self.sign(b"uds-client/v1", &challenge).as_bytes())
            .await
    }
}

fn uid() -> u32 {
    unsafe { libc::geteuid() }
}
fn peer_ok(io: &UnixStream) -> bool {
    io.peer_cred().is_ok_and(|p| p.uid() == uid())
}

// Canonicalize the parent only. Refuse a symlink at the socket itself and
// parent directories that another local principal can replace or modify.
fn private_path(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let dir = path.parent().unwrap().canonicalize()?;
    for (depth, ancestor) in dir.ancestors().enumerate() {
        let m = ancestor.symlink_metadata()?;
        if !m.is_dir()
            || if depth == 0 {
                m.uid() != uid() || m.mode() & 0o077 != 0
            } else {
                m.uid() != 0 && m.uid() != uid() || m.mode() & 0o022 != 0 && m.mode() & 0o1000 == 0
            }
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(dir.join(path.file_name().unwrap()))
}
fn socket_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let m = path.symlink_metadata()?;
    if !m.file_type().is_socket() || m.uid() != uid() || m.mode() & 0o777 != 0o600 || m.nlink() != 1
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(m)
}
fn private_file(path: &Path, create: bool, write: bool, exclusive: bool) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(write)
        .create(create && !exclusive)
        .create_new(exclusive)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file() || m.uid() != uid() || m.mode() & 0o077 != 0 || m.nlink() != 1 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(f)
}

async fn recv(io: &mut UnixStream) -> io::Result<Vec<u8>> {
    recv_bounded(io, LIMIT).await
}
async fn recv_bounded(io: &mut UnixStream, limit: usize) -> io::Result<Vec<u8>> {
    let size = io.read_u32().await? as usize;
    if size == 0 || size > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; size];
    io.read_exact(&mut bytes).await?;
    Ok(bytes)
}
async fn send(io: &mut UnixStream, bytes: &[u8]) -> io::Result<()> {
    io.write_u32(bytes.len() as u32).await?;
    io.write_all(bytes).await
}

pub(super) struct Client {
    socket: PathBuf,
    auth: Auth,
    slots: Semaphore,
    hint_slots: Semaphore,
    pub(super) conversations: bool,
}

pub(super) struct ConversationSocket(UnixStream);

impl ConversationSocket {
    pub(super) async fn commit(&mut self, output: Value) -> Result<()> {
        let bytes = serde_json::to_vec(&output).or_unavailable()?;
        if bytes.len() > CONVERSATION_OUTPUT { return Err(too_large()); }
        let reply = timeout(TIMEOUT, async {
            send(&mut self.0, &bytes).await?;
            recv_bounded(&mut self.0, 4096).await
        })
        .await
        .or_unavailable()?
        .or_unavailable()?;
        conversation_result(serde_json::from_slice(&reply).or_unavailable()?)?;
        Ok(())
    }
}
impl Client {
    pub(super) fn new(
        socket: PathBuf,
        owner: String,
        key: &[u8],
        identity: Option<&[u8]>,
    ) -> Result<Self> {
        Ok(Self {
            socket,
            auth: Auth::new(&owner, key, identity)?,
            slots: Semaphore::new(SLOTS),
            hint_slots: Semaphore::new(HINT_SLOTS / 2),
            conversations: false,
        })
    }

    async fn connect(&self) -> io::Result<UnixStream> {
        // Only retry before authenticating or writing any request. Never replay a turn.
        for _ in 0..20 {
            match self.dial().await {
                Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                result => return result,
            }
        }
        self.dial().await
    }

    async fn dial(&self) -> io::Result<UnixStream> {
        // Validate on every connection, including after an authority restart.
        let path = private_path(&self.socket)?;
        socket_metadata(&path)?;
        let mut io = UnixStream::connect(path).await?;
        if !peer_ok(&io) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.auth.authenticate_server(&mut io).await?;
        Ok(io)
    }

    pub(super) async fn begin(
        &self,
        args: Vec<Value>,
        memory: &mut Option<crate::transport::budget::Reservation>,
    ) -> Result<(ConversationSocket, Vec<Value>)> {
        let bytes = serde_json::to_vec(&Request {
            op: "conv_begin".into(),
            args,
        })
        .or_unavailable()?;
        if bytes.len() > CONVERSATION_INPUT {
            return Err(too_large());
        }
        let (io, reply) = timeout(TIMEOUT, async {
            let _slot = self.slots.acquire().await.or_unavailable()?;
            let mut io = self.connect().await.or_unavailable()?;
            send(&mut io, &bytes).await.or_unavailable()?;
            let size = io.read_u32().await.or_unavailable()? as usize;
            if size == 0 || size > CONVERSATION_REPLAY { return Err(unavailable()); }
            if let Some(reservation) = memory.as_mut() { reservation.resize(65536 + size * 32)?; }
            let mut reply = vec![0; size];
            io.read_exact(&mut reply).await.or_unavailable()?;
            Ok((io, reply))
        })
        .await
        .or_unavailable()??;
        let value = conversation_result(serde_json::from_slice(&reply).or_unavailable()?)?;
        match value {
            Value::Array(items) => Ok((ConversationSocket(io), items)),
            _ => Err(unavailable()),
        }
    }
    pub(super) async fn call(&self, op: &str, args: Vec<Value>) -> Result<Value> {
        let hint = is_reasoning(op);
        let deadline = tokio::time::Instant::now() + if hint { HINT_TIMEOUT } else { TIMEOUT };
        let slots = if hint { &self.hint_slots } else { &self.slots };
        let _slot = tokio::time::timeout_at(deadline, slots.acquire())
            .await
            .or_unavailable()?
            .or_unavailable()?;
        let limit = if hint { HINT_LIMIT } else { LIMIT };
        let request = Request {
            op: op.to_owned(),
            args,
        };
        let bytes = serde_json::to_vec(&request).or_unavailable()?;
        if bytes.len() > limit {
            return Err(too_large());
        }
        let result = tokio::time::timeout_at(deadline, async {
            let mut io = if hint { self.dial().await? } else { self.connect().await? };
            send(&mut io, &bytes).await?;
            recv_bounded(&mut io, limit).await
        })
        .await
        .or_unavailable()?
        .or_unavailable()?;
        let reply = serde_json::from_slice(&result).or_unavailable()?;
        if op.starts_with("conv_") { return conversation_result(reply); }
        match reply {
            Response::Ok(value) if op != "hello" || value.as_u64() == Some(1) => Ok(value),
            Response::Error(404) => Err(missing()),
            Response::Error(413) => Err(too_large()),
            Response::Error(507) => Err(full()),
            _ => Err(unavailable()),
        }
    }
}

struct Socket {
    path: PathBuf,
    _lock: File,
    inode: Option<(u64, u64)>,
}
impl Drop for Socket {
    fn drop(&mut self) {
        if self
            .path
            .symlink_metadata()
            .is_ok_and(|m| self.inode == Some((m.dev(), m.ino())))
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}
impl Socket {
    async fn bind(path: &Path) -> std::result::Result<(Self, UnixListener), StartupError> {
        let path = private_path(path)?;
        let lock = private_file(
            &path.parent().unwrap().join(".history-socket.lock"),
            true,
            true,
            false,
        )?;
        FileExt::try_lock_exclusive(&lock)?;
        match socket_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Ok(_) => match timeout(Duration::from_secs(1), UnixStream::connect(&path)).await {
                Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(&path)?
                }
                _ => return Err("history authority socket is already in use".into()),
            },
            Err(e) => return Err(e.into()),
        }
        let listener = UnixListener::bind(&path)?;
        let mut socket = Self {
            path,
            _lock: lock,
            inode: None,
        };
        let meta = socket.path.symlink_metadata()?;
        socket.inode = Some((meta.dev(), meta.ino()));
        fs::set_permissions(&socket.path, fs::Permissions::from_mode(0o600))?;
        Ok((socket, listener))
    }
}

struct Store {
    db: LocalHistory,
    // Drop the DB and its responses.lock before releasing the generation locks.
    _seal: File,
    _wg_owner: Option<File>,
}
impl Store {
    fn open(config: Config, auth: &Auth) -> std::result::Result<(Self, Hints), StartupError> {
        let dir = private_path(&config.directory)?;
        let create = matches!(config.init, Init::CreateNew);
        let wg_owner = if config.owner.starts_with("wgnew") {
            Some(if create {
                Domain::lock_new(dir.clone(), config.owner)?
            } else {
                Domain::lock_existing(dir.clone(), config.owner)?
            })
        } else {
            if create {
                fs::DirBuilder::new().mode(0o700).create(&dir)?;
            } else {
                let meta = dir.symlink_metadata()?;
                if !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o077 != 0 {
                    return Err("unsafe history authority directory".into());
                }
            }
            None
        };
        let mut seal = private_file(&dir.join(SEAL), create, create, create)?;
        FileExt::try_lock_exclusive(&seal)?;
        if !create {
            let mut got = Vec::new();
            (&mut seal).take(65).read_to_end(&mut got)?;
            if !auth.check(b"uds-disk-generation/v1", b"", &got) {
                return Err("history authority generation/key mismatch".into());
            }
        }
        let db = LocalHistory::open_inner(&dir, config.capacity, true, create)?;
        if create {
            seal.write_all(auth.sign(b"uds-disk-generation/v1", b"").as_bytes())?;
            seal.sync_all()?;
            File::open(&dir)?.sync_all()?;
            File::open(dir.parent().unwrap())?.sync_all()?;
        }
        let hints = Hints::new(&db, config.capacity);
        let store = Self {
            db,
            _seal: seal,
            _wg_owner: wg_owner,
        };
        Ok((store, hints))
    }
}

/// Owns the socket, generation seal, responses.lock, and any WG marker for its lifetime.
/// Use an absolute 0600 socket in a precreated private directory owned by the
/// same dedicated UID as the connecting gateways. No TCP listener is provided.
pub struct Authority {
    listener: UnixListener,
    _socket: Socket,
    hints: Arc<Hints>,
    store: Arc<Mutex<Store>>,
    owner: Arc<str>,
    auth: Arc<Auth>,
}
impl Authority {
    /// Provision a new generation without accepting any RPCs.
    pub async fn initialize(config: Config) -> std::result::Result<(), StartupError> {
        if !matches!(config.init, Init::CreateNew) {
            return Err("authority initialization requires CreateNew".into());
        }
        let authority = Self::bind(config).await?;
        drop(authority);
        Ok(())
    }

    pub async fn bind(config: Config) -> std::result::Result<Self, StartupError> {
        let owner = Arc::from(config.owner.as_str());
        let auth = Arc::new(Auth::new(
            &config.owner,
            &config.key,
            config.identity_key.as_deref(),
        )?);
        let (socket, listener) = Socket::bind(&config.socket).await?;
        let (store, hints) = {
            let auth = auth.clone();
            tokio::task::spawn_blocking(move || Store::open(config, &auth)).await??
        };
        Ok(Self {
            listener,
            _socket: socket,
            hints: Arc::new(hints),
            store: Arc::new(Mutex::new(store)),
            owner,
            auth,
        })
    }

    pub async fn serve_until(self, shutdown: impl Future<Output = ()>) -> io::Result<()> {
        let slots = Arc::new(Semaphore::new(SLOTS));
        let conversation_slots = Arc::new(Semaphore::new(CONVERSATION_SLOTS));
        let mut tasks = JoinSet::new();
        let (stop_hints, stopped) = tokio::sync::oneshot::channel();
        let hint_maintenance = tokio::spawn(self.hints.clone().maintain(stopped));
        let tick = tokio::time::sleep(super::MAINTENANCE_IDLE);
        tokio::pin!(tick);
        let mut cleaning = false;
        tokio::pin!(shutdown);
        let outcome = loop {
            tokio::select! {
                _ = &mut shutdown => break Ok(()),
                done = tasks.join_next(), if !tasks.is_empty() => {
                    if let Some(Ok(Some(delay))) = done {
                        cleaning = false;
                        tick.as_mut().reset(tokio::time::Instant::now() + delay);
                    }
                }
                _ = &mut tick, if !cleaning => {
                    // FIFO behind pending reads/writes, never more than one maintenance turn.
                    cleaning = true;
                    let store = self.store.clone();
                    tasks.spawn_blocking(move || Some(store.blocking_lock().db.maintenance_delay()));
                }
                (accepted, slot) = async {
                    let slot = slots.clone().acquire_owned().await.expect("authority slots stay open");
                    (self.listener.accept().await, slot)
                } => {
                    let (io, _) = match accepted {
                        Ok(pair) => pair,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => break Err(e),
                    };
                    if peer_ok(&io) {
                        let (auth, store, owner) = (self.auth.clone(), self.store.clone(), self.owner.clone());
                        let conversation_slots = conversation_slots.clone();
                        let hints = self.hints.clone();
                        tasks.spawn(async move {
                            let _ = serve_one(io, auth, store, owner, slot, conversation_slots, hints).await;
                            None
                        });
                    }
                }
            }
        };
        drop(self.listener);
        let _ = stop_hints.send(());
        while tasks.join_next().await.is_some() {}
        let _ = hint_maintenance.await;
        outcome
    }
}

async fn serve_one(
    mut io: UnixStream,
    auth: Arc<Auth>,
    store: Arc<Mutex<Store>>,
    owner: Arc<str>,
    slot: tokio::sync::OwnedSemaphorePermit,
    conversation_slots: Arc<Semaphore>,
    hints: Arc<Hints>,
) -> io::Result<()> {
    let bytes = timeout(TIMEOUT, async {
        auth.authenticate_client(&mut io).await?;
        recv(&mut io).await
    })
    .await??;
    // Once received, dispatch owns the permit and the DB even if the client
    // disconnects or times out. Never try a second writer or replay the write.
    let (request, slot) = tokio::task::spawn_blocking(move || {
        let request = serde_json::from_slice::<Request>(&bytes).or_unavailable().and_then(|req| {
            if bytes.len() > HINT_LIMIT && is_reasoning(&req.op) {
                return Err(too_large());
            }
            Ok(req)
        });
        (request, slot)
    }).await?;
    if request.as_ref().is_ok_and(|req| is_reasoning(&req.op)) {
        drop(slot);
        return hints.serve(&mut io, request.expect("validated request")).await;
    }
    if request.as_ref().is_ok_and(|request| request.op == "conv_begin") {
        let args = request.expect("validated request").args;
        let lease_slot = match conversation_slots.try_acquire_owned() {
            Ok(slot) => slot,
            Err(_) => {
                let (result, _slot) = tokio::task::spawn_blocking(move || {
                    let result = begin_arguments(args).and_then(|(access, retry, _)| {
                        store
                            .blocking_lock()
                            .db
                            .check_conversation_conflict(&access, &retry)?;
                        Err(unavailable())
                    });
                    (result, slot)
                }).await?;
                return send_conversation_reply(&mut io, result).await;
            }
        };
        drop(slot);
        return serve_conversation(&mut io, store, args, lease_slot).await;
    }
    let (bytes, _slot) = tokio::task::spawn_blocking(move || {
        let is_conversation = request
            .as_ref()
            .is_ok_and(|req| req.op.starts_with("conv_"));
        let result = request.and_then(|req| dispatch(&store, &owner, req));
        let reply = if is_conversation {
            conv_reply(result)
        } else {
            result.map_or_else(|e| Response::Error(e.status), Response::Ok)
        };
        let mut bytes = serde_json::to_vec(&reply)?;
        if bytes.len() > LIMIT {
            bytes = serde_json::to_vec(&Response::Error(413))?;
        }
        Ok::<_, serde_json::Error>((bytes, slot))
    })
    .await??;
    timeout(TIMEOUT, send(&mut io, &bytes)).await?
}

fn conv_reply(result: Result<Value>) -> Response {
    result.map_or_else(|error| Response::ConversationError(error.status, error.code, error.message), Response::Ok)
}

async fn send_conversation_reply(io: &mut UnixStream, result: Result<Value>) -> io::Result<()> {
    let raw = serde_json::to_vec(&conv_reply(result))?;
    if raw.len() > CONVERSATION_REPLAY {
        let error = serde_json::to_vec(&conv_reply(Err(too_large())))?;
        return timeout(TIMEOUT, send(io, &error)).await?;
    }
    timeout(TIMEOUT, send(io, &raw)).await?
}

fn hex_arg(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| is_hex(s, 64)).ok_or_else(unavailable)
}

fn conversation_id(v: &Value) -> Result<&str> {
    v.as_str()
        .filter(|s| conversations::valid_id(s))
        .ok_or_else(conversations::not_found)
}

fn begin_arguments(args: Vec<Value>) -> Result<(conversations::Access, String, Vec<Value>)> {
    let [id, owner, scope, model, retry, items]: [Value; 6] = args.try_into().or_unavailable()?;
    let id = conversation_id(&id)?;
    let owner = hex_arg(&owner)?;
    let scope = hex_arg(&scope)?;
    let model = model.as_str().filter(|v| !v.is_empty() && v.len() <= 256).ok_or_else(unavailable)?;
    let retry = hex_arg(&retry)?;
    let Value::Array(items) = items else { return Err(unavailable()); };
    Ok((conversations::Access { id:id.into(), owner:owner.into(), scope:scope.into(), model:model.into() },
        retry.into(), items))
}

async fn serve_conversation(
    io: &mut UnixStream,
    store: Arc<Mutex<Store>>,
    args: Vec<Value>,
    slot: tokio::sync::OwnedSemaphorePermit,
) -> io::Result<()> {
    let db = store.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        let result = begin_arguments(args).and_then(|(access, retry, items)| {
            db.blocking_lock()
                .db
                .prepare_conversation_snapshot(access, items, None, Some(retry))
        });
        (result, slot)
    }).await?;
    let (pending, replay) = match prepared.0 {
        Ok(pair) => pair,
        Err(error) => return send_conversation_reply(io, Err(error)).await,
    };
    send_conversation_reply(io, Ok(Value::Array(replay))).await?;
    // The socket owns the lease. EOF, cancellation, or a timeout drops it.
    // The attempted idempotency key stays in SQLite even without a commit.
    let raw = timeout(CONVERSATION_LEASE, recv_bounded(io, CONVERSATION_OUTPUT)).await??;
    let slot = prepared.1;
    let (result, _slot) = tokio::task::spawn_blocking(move || {
        let result = serde_json::from_slice::<Value>(&raw)
            .or_unavailable()
            .and_then(|output| {
                if !output.is_array() {
                    return Err(unavailable());
                }
                store
                    .blocking_lock()
                    .db
                    .commit_conversation(&pending, output)?;
                Ok(Value::Null)
            });
        (result, slot)
    }).await?;
    send_conversation_reply(io, result).await
}

fn dispatch(store: &Mutex<Store>, owner: &str, request: Request) -> Result<Value> {
    let Request { op, args } = request;
    if op == "hello" && args.is_empty() {
        return Ok(Value::from(1));
    }
    match (op.as_str(), args.as_slice()) {
        ("conv_cap", []) => return Ok(json!(1)),
        ("conv_get", [id, principal]) => {
            let id = conversation_id(id)?;
            let principal = hex_arg(principal)?;
            return store
                .blocking_lock()
                .db
                .conversation_summary(id, principal);
        }
        ("conv_create", [principal, metadata, retry]) => {
            let principal = hex_arg(principal)?;
            if !metadata.is_object() || (!retry.is_null() && !retry.as_str().is_some_and(|v| is_hex(v, 64))) {
                return Err(unavailable());
            }
            return store.blocking_lock().db.insert_keyed(
                principal,
                metadata.clone(),
                vec![],
                retry.as_str(),
            );
        }
        _ => ()
    }
    if !(matches!(op.as_str(), "room" | "read") && args.len() == 3
        || op == "write" && args.len() == 6)
    {
        return Err(unavailable());
    }
    let (id_owner, root) = args[0].as_str().and_then(parse_id).ok_or_else(missing)?;
    if !args[1].as_str().is_some_and(|s| is_hex(s, 64))
        || !args[2]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 256)
    {
        return Err(missing());
    }
    // An imported ID retains its original owner. Only the exact existing
    // parent and scope can authorize a continuation; no foreign roots are issued.
    if op == "room" && id_owner != owner
        || op == "write"
            && if args[3].is_null() {
                id_owner != owner
            } else {
                args[3].as_str().and_then(parse_id) != Some((id_owner, root))
            }
    {
        return Err(missing());
    }
    store.blocking_lock().db.dispatch(&op, &args)
}
