mod cache;
mod config;
mod http_api;
mod jobs;
mod policy;
mod spool;

use axum::{
    Json,
    body::Body,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use cache::{Cache, Generation, Lease};
use config::{Config, Limits};
use jobs::{Job, Output, Service};
use policy::{Context, Upload, header, valid_key};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use spool::{Allocation, Spool, Stamp, open_checked};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Notify, Semaphore, watch},
    task::JoinSet,
    time::timeout,
};
const MIB: u64 = 1 << 20;
const GIB: u64 = 1024 * MIB;
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64
}
#[derive(Clone, Copy, Debug)]
struct Error(u16, &'static str);
const MISS: Error = Error(404, "media_job_not_found");
const LARGE: Error = Error(413, "media_too_large");
const SPOOL: Error = Error(503, "media_spool_unavailable");
const STOP: Error = Error(503, "media_worker_unavailable");
const FAILED: Error = Error(502, "media_worker_failed");
const TIMEOUT: Error = Error(504, "media_conversion_timeout");
impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        SPOOL
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (
            StatusCode::from_u16(self.0).unwrap(),
            Json(json!({"error":self.1})),
        )
            .into_response()
    }
}

fn resolved(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(p) => Ok(p),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let absolute = std::path::absolute(path)?;
            let parent = absolute.parent().ok_or(e)?;
            let mut dir = resolved(parent)?;
            if absolute.ends_with("..") {
                dir.pop();
            } else if let Some(base) = absolute.file_name() {
                dir.push(base)
            }
            Ok(dir)
        }
        Err(e) => Err(e),
    }
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    use tokio::signal::unix::{SignalKind, signal};
    let cfg = Config::parse()?;
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    config::private_dir(&cfg.spool)?;
    let _lock = config::lock(&cfg.spool)?;
    if cfg.socket.try_exists()? {
        return Err("socket path already exists".into());
    }
    if let Some(dir) = cfg.socket.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o750)
            .create(dir)?;
    }
    let root = cfg.spool.canonicalize()?;
    let paths = [root.join("image"), root.join("video")];
    for path in &paths {
        config::private_dir(path)?;
        if !path.symlink_metadata()?.is_dir() {
            return Err("invalid spool directory".into());
        }
    }
    if cfg.capacity != 0
        && let Ok(cache) = resolved(&cfg.cache)
        && (root.starts_with(&cache) || paths.iter().any(|p| cache.starts_with(p)))
    {
        return Err("cache must be separate from the transient spool".into());
    }
    let cache = if cfg.capacity == 0 {
        None
    } else {
        match Cache::open(&cfg, &paths) {
            Ok(c) => Some(Arc::new(c)),
            Err(e) => {
                eprintln!("Persistent media cache unavailable: {e}");
                None
            }
        }
    };
    let codec = std::env::current_exe()?.with_file_name("shim-codec");
    let mut pools = Vec::new();
    for (limits, path) in cfg.pools.into_iter().zip(paths) {
        for entry in fs::read_dir(&path)? {
            let e = entry?;
            if e.file_name().as_encoded_bytes().starts_with(b"job-") && e.file_type()?.is_dir() {
                fs::remove_dir_all(e.path())?
            }
        }
        pools.push(Arc::new(Service::new(
            limits,
            path,
            codec.clone(),
            &cfg,
            cache.clone(),
        )));
    }
    // Bind directly: never unlink a socket owned by another process.
    unsafe {
        libc::umask(0o007);
    }
    let socket = tokio::net::UnixListener::bind(&cfg.socket)?;
    let inode = cfg.socket.symlink_metadata()?.ino();
    let (stop, rx) = watch::channel(false);
    let mut tasks = JoinSet::new();
    for s in &pools {
        tasks.spawn(s.clone().dispatch(rx.clone()));
    }
    if let Some(c) = &cache {
        tasks.spawn(c.clone().maintenance(rx));
    }
    let mut conns = JoinSet::new();
    let result = loop {
        tokio::select! {
            _ = term.recv() => break Ok(()),
            _ = interrupt.recv() => break Ok(()),
            Some(_) = conns.join_next(), if !conns.is_empty() => {},
            result = socket.accept() => {
                let (mut stream, _) = match result { Ok(c) => c, Err(e) => break Err(e) };
                let pair = [pools[0].clone(), pools[1].clone()];
                conns.spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let service = hyper::service::service_fn(move |request| http_api::handle(pair.clone(), request));
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(&mut stream), service).await;
                    // After an early rejection, allow the client to finish sending buffered
                    // bytes and receive the status instead of a Unix socket reset.
                    let _ = stream.shutdown().await;
                    let _ = timeout(Duration::from_millis(250),
                        tokio::io::copy(&mut stream.take(256*MIB), &mut tokio::io::sink())).await;
                });
            }
        }
    };
    drop(socket);
    stop.send_replace(true);
    conns.shutdown().await;
    while let Some(res) = tasks.join_next().await {
        res?;
    }
    if let Some(c) = cache {
        c.close().await;
    }
    for s in &pools {
        s.clear();
    }
    if cfg
        .socket
        .symlink_metadata()
        .is_ok_and(|m| m.ino() == inode)
    {
        fs::remove_file(&cfg.socket)?;
    }
    Ok(result?)
}
