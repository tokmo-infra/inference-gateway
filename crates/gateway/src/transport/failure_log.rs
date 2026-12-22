//! Node-local failure capture. Request tasks enqueue records for the disk writer.
use super::budget::{Budget, Reservation};
use axum::body::Bytes;
use base64::{Engine, engine::general_purpose::STANDARD};
use fs2::FileExt;
use http::HeaderMap;
use serde_json::{Map, Value, json};
use std::sync::mpsc;
use std::{
    cmp::Reverse,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

pub const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
pub const NODE_MAX_BYTES: u64 = 8 << 30;
pub const MAX_BYTES: u64 = NODE_MAX_BYTES - super::failure_reason::MAX_BYTES;
pub const DEFAULT_DIR: &str = "/var/log/shim-failure-requests";
pub const DEFAULT_BACKUPS: usize = 7;
pub const DEFAULT_FILE_MIB: usize = (MAX_BYTES / ((DEFAULT_BACKUPS as u64 + 1) << 20)) as usize;

const HEADERS: &[&str] = &[
    "content-type",
    "content-length",
    "user-agent",
    "x-request-id",
    "x-new-api-request-id",
    "x-oneapi-request-id",
    "x-correlation-id",
    "x-channel-id",
    "x-channel-name",
    "x-retry-chain",
    "x-token-name",
    "x-group",
    "x-native-format",
    "x-billing-source",
];

#[derive(Default)]
struct Counters {
    written: AtomicU64,
    dropped: AtomicU64,
    errors: AtomicU64,
    omitted: AtomicU64,
}

pub struct FailureLog {
    sender: mpsc::SyncSender<Record>,
    counters: Arc<Counters>,
    budget: Arc<Budget>,
    max_body: usize,
    disk_budget: u64,
}

pub struct Record {
    metadata: Value,
    headers: [Option<HeaderMap>; 3],
    bodies: [BodyCapture; 3],
}

const PARTS: [&str; 3] = ["request", "response", "upstream"];

// Retain bounded references to bytes already read or produced. Encode on the writer.
struct BodyCapture {
    chunks: Vec<Bytes>,
    bytes: usize,
    seen: usize,
    limit: usize,
    reservation: Reservation,
    state: &'static str,
}
impl BodyCapture {
    fn add(&mut self, raw: &Bytes) {
        self.seen = self.seen.saturating_add(raw.len());
        if !matches!(self.state, "not_read" | "captured") {
            return;
        }
        let keep = raw.len().min(self.limit - self.bytes);
        if keep != 0 {
            let charge = self.bytes + keep + (self.chunks.len() + 1) * 2 * size_of::<Bytes>();
            if self.reservation.resize(charge).is_err() {
                self.state = "memory_limit";
                return;
            }
            self.chunks.push(if keep == raw.len() {
                raw.clone()
            } else {
                Bytes::copy_from_slice(&raw[..keep])
            });
            self.bytes += keep;
        }
        self.state = if keep == raw.len() {
            "captured"
        } else {
            "over_limit"
        };
    }
    fn materialize(&self, name: &str, metadata: &mut Value) {
        metadata[format!("{name}_body_capture")] = json!(self.state);
        if self.state == "not_read" {
            return;
        }
        metadata[format!("{name}_body_bytes")] = json!(self.seen);
        if self.bytes != 0 || self.state == "captured" {
            let mut encoded = Vec::with_capacity(self.bytes.div_ceil(3) * 4);
            let mut encoder = base64::write::EncoderWriter::new(&mut encoded, &STANDARD);
            for chunk in &self.chunks {
                encoder.write_all(chunk).expect("encoding into Vec");
            }
            encoder.finish().expect("encoding into Vec");
            drop(encoder);
            metadata[format!("{name}_body_b64")] =
                Value::String(String::from_utf8(encoded).expect("base64 is ASCII"));
        }
    }
}

impl Record {
    pub fn put(&mut self, name: &str, value: Value) {
        self.metadata[name] = value;
    }
    pub fn stage(&mut self, stage: &str) {
        self.put("stage", json!(stage));
    }
    pub fn error(&mut self, e: &crate::error::ApiError) {
        self.put(
            "error",
            json!({"code":e.code,"message":e.message,"param":e.param}),
        );
    }
    pub fn request_body(&mut self, raw: &Bytes, partial: bool) {
        self.bodies[0].add(raw);
        if partial && self.bodies[0].state == "captured" {
            self.bodies[0].state = "partial_read";
        }
    }
    pub fn response_headers(&mut self, headers: &HeaderMap) {
        self.headers[1] = Some(headers.clone());
    }
    pub fn response_body(&mut self, raw: &Bytes) {
        self.bodies[1].add(raw);
    }
    pub fn upstream_headers(&mut self, headers: &HeaderMap) {
        self.headers[2] = Some(headers.clone());
    }
    pub fn upstream_body(&mut self, raw: &Bytes, clipped: bool) {
        self.bodies[2].add(raw);
        if clipped && self.bodies[2].state == "captured" {
            self.bodies[2].state = "read_limit";
        }
    }
    fn materialize(&mut self) {
        let request = self.headers[0].as_ref().unwrap();
        self.metadata["request_headers"] = Value::Object(
            HEADERS
                .iter()
                .filter_map(|name| {
                    let values: Vec<_> = request
                        .get_all(*name)
                        .iter()
                        .take(4)
                        .filter_map(|v| v.to_str().ok())
                        .map(|v| v.chars().take(512).collect::<String>())
                        .collect();
                    (!values.is_empty()).then(|| (name.to_string(), json!(values)))
                })
                .collect(),
        );
        for (i, name) in PARTS.into_iter().enumerate() {
            if let Some(headers) = &self.headers[i] {
                let raw: Map<String, Value> = headers
                    .keys()
                    .map(|name| {
                        let values = headers
                            .get_all(name)
                            .iter()
                            .map(|v| STANDARD.encode(v.as_bytes()))
                            .collect::<Vec<_>>();
                        (name.to_string(), json!(values))
                    })
                    .collect();
                self.metadata[format!("{name}_headers_b64")] = Value::Object(raw);
            }
            self.bodies[i].materialize(name, &mut self.metadata);
        }
    }
}

pub fn safe_route(s: &str) -> String {
    let Ok(mut u) = reqwest::Url::parse(s) else {
        return "-".into();
    };
    let _ = u.set_username("");
    let _ = u.set_password(None);
    u.set_query(None);
    u.set_fragment(None);
    u.to_string()
}

impl FailureLog {
    pub fn start(
        dir: PathBuf,
        node: String,
        max_body: usize,
        max_memory: usize,
        max_file: u64,
        backups: usize,
    ) -> io::Result<Self> {
        if !valid_disk_budget(max_file, backups) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "failure log file size times (backups + 1) exceeds the Rust allocation",
            ));
        }
        if !dir.is_absolute()
            || node.is_empty()
            || node.len() > 64
            || !node
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid failure log directory or node",
            ));
        }
        let pool = super::shared_diagnostics::Pool::configured("raw")?;
        let shared = pool.is_some();
        let lock = if shared {
            None
        } else {
            let meta = fs::symlink_metadata(&dir)?;
            if !meta.is_dir()
                || meta.permissions().mode() & 0o777 != 0o700
                || meta.uid() != unsafe { libc::geteuid() }
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "failure log directory must be owned by the service and mode 0700",
                ));
            }
            let lock = private_file(&dir.join("failures.lock"))?;
            FileExt::try_lock_exclusive(&lock)?;
            check_segments(&dir, max_file, backups)?;
            private_file(&dir.join("failures.jsonl"))?;
            Some(lock)
        };
        let counters = Arc::new(Counters::default());
        let worker = counters.clone();
        let (sender, receiver) = mpsc::sync_channel::<Record>(64);
        std::thread::Builder::new()
            .name("shim-failure-log".into())
            .spawn(move || {
                let _lock = lock;
                let mut next_expiry = SystemTime::UNIX_EPOCH;
                let mut maintenance = || match &pool {
                    Some(p) => p.write(None),
                    None => {
                        let now = SystemTime::now();
                        if now >= next_expiry {
                            next_expiry = expire(&dir, backups, now)?;
                        }
                        Ok(())
                    }
                };
                if maintenance().is_err() {
                    worker.errors.fetch_add(1, Ordering::Relaxed);
                }
                loop {
                    let mut record = match receiver.recv_timeout(Duration::from_secs(30)) {
                        Ok(record) => record,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if maintenance().is_err() {
                                worker.errors.fetch_add(1, Ordering::Relaxed);
                            }
                            continue;
                        }
                    };
                    let prepare = |record: &mut Record| {
                        record.put("node", json!(node));
                        for body in &record.bodies {
                            if !matches!(body.state, "captured" | "not_read") {
                                worker.omitted.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        record.materialize();
                    };
                    if let Some(pool) = &pool {
                        use super::shared_diagnostics::Batch;
                        let mut batch = Batch::default();
                        for mut item in std::iter::once(record).chain(receiver.try_iter()).take(32)
                        {
                            prepare(&mut item);
                            match encode(max_file, &mut item.metadata) {
                                Ok((line, omitted)) => {
                                    if omitted {
                                        worker.omitted.fetch_add(1, Ordering::Relaxed);
                                    }
                                    if Batch::large(&line) {
                                        batch.flush(pool, &worker.written, &worker.errors);
                                    }
                                    batch.push(line);
                                    if batch.full() {
                                        break;
                                    }
                                }
                                Err(_) => {
                                    worker.errors.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        batch.flush(pool, &worker.written, &worker.errors);
                        continue;
                    }
                    prepare(&mut record);
                    match maintenance()
                        .and_then(|_| append(&dir, max_file, backups, &mut record.metadata))
                    {
                        Ok(omitted) => {
                            worker.written.fetch_add(1, Ordering::Relaxed);
                            if omitted {
                                worker.omitted.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(_) => {
                            worker.errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            })?;
        Ok(Self {
            sender,
            counters,
            budget: Budget::new(max_memory),
            max_body,
            disk_budget: if shared {
                super::shared_diagnostics::CAP
            } else {
                max_file * (backups as u64 + 1)
            },
        })
    }
    pub fn record(
        &self,
        id: &str,
        path: &str,
        source: &str,
        request: &axum::extract::Request,
    ) -> Record {
        Record {
            metadata: json!({"schema_version":2,"layer":"rust_gateway","request_id":id,
                "method":request.method().as_str(),"path":path,"request_uri":request.uri().to_string(),
                "request_http_version":format!("{:?}", request.version()),"source":source}),
            headers: [Some(request.headers().clone()), None, None],
            bodies: std::array::from_fn(|_| BodyCapture {
                chunks: Vec::new(),
                bytes: 0,
                seen: 0,
                limit: self.max_body,
                reservation: self.budget.reservation(),
                state: "not_read",
            }),
        }
    }
    pub fn submit(&self, mut record: Record, status: u16, http_status: Option<u16>) {
        record.put("timestamp", json!(chrono::Utc::now().to_rfc3339()));
        record.put("status", json!(status));
        record.put("http_status", json!(http_status));
        if self.sender.try_send(record).is_err() {
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub fn metrics(&self) -> String {
        format!(
            "shim_failure_log_written_total {}\nshim_failure_log_dropped_total {}\nshim_failure_log_write_errors_total {}\nshim_failure_log_omitted_bodies_total {}\nshim_failure_log_retention_seconds {}\nshim_failure_log_max_bytes {}\n",
            self.counters.written.load(Ordering::Relaxed),
            self.counters.dropped.load(Ordering::Relaxed),
            self.counters.errors.load(Ordering::Relaxed),
            self.counters.omitted.load(Ordering::Relaxed),
            RETENTION.as_secs(),
            self.disk_budget,
        )
    }
}

fn valid_disk_budget(max_file: u64, backups: usize) -> bool {
    max_file != 0 && backups <= 31 && max_file <= MAX_BYTES / (backups as u64 + 1)
}

fn check_segments(dir: &Path, max_file: u64, backups: usize) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let allowed = if name == "failures.jsonl" {
            true
        } else if let Some(suffix) = name.strip_prefix("failures.jsonl.") {
            suffix
                .parse::<usize>()
                .is_ok_and(|n| (1..=backups).contains(&n) && n.to_string() == suffix)
        } else {
            continue;
        };
        if !allowed || private_file(&entry.path())?.metadata()?.len() > max_file {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "existing failure log segments exceed the configured retention; archive or remove them first",
            ));
        }
    }
    Ok(())
}

fn private_file(path: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file()
        || meta.permissions().mode() & 0o777 != 0o600
        || meta.nlink() != 1
        || meta.uid() != unsafe { libc::geteuid() }
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected failure log file type, access or owner",
        ));
    }
    Ok(f)
}

// mtime is kept at the first append to each segment. Expire the entire
// segment at that record's deadline, including the active segment when idle.
fn expire(dir: &Path, backups: usize, now: SystemTime) -> io::Result<SystemTime> {
    // With one writer, newly created segments cannot expire before this scan's deadline.
    let mut oldest = now;
    for i in 0..=backups {
        let path = if i == 0 {
            dir.join("failures.jsonl")
        } else {
            dir.join(format!("failures.jsonl.{i}"))
        };
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {
                let first = meta.modified()?;
                if now.duration_since(first).is_ok_and(|age| age >= RETENTION) {
                    fs::remove_file(path)?;
                } else {
                    oldest = oldest.min(first);
                }
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(oldest + RETENTION)
}

fn rotate(dir: &Path, path: &Path, backups: usize) -> io::Result<()> {
    if backups == 0 {
        return fs::remove_file(path);
    }
    let numbered = |i| dir.join(format!("failures.jsonl.{i}"));
    let mut segments = Vec::new();
    for i in 1..=backups {
        let meta = match fs::symlink_metadata(numbered(i)) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let first = meta.modified()?;
        let used = meta.accessed().unwrap_or(first).max(first);
        segments.push((used, Reverse(i)));
    }
    if segments.len() == backups {
        // Reclaim whole slots, breaking access-time ties in favor of newer segments.
        segments.sort_unstable();
        for (_, Reverse(i)) in segments.drain(..(backups + 1).div_ceil(5)) {
            fs::remove_file(numbered(i))?;
        }
        segments.sort_unstable_by_key(|&(_, Reverse(i))| i);
    }
    // Close holes from expiry or LRU before shifting; never overwrite a survivor.
    for (slot, &(_, Reverse(i))) in segments.iter().enumerate() {
        if i != slot + 1 {
            fs::rename(numbered(i), numbered(slot + 1))?;
        }
    }
    for i in (1..=segments.len()).rev() {
        fs::rename(numbered(i), numbered(i + 1))?;
    }
    fs::rename(path, numbered(1))
}

fn append(dir: &Path, max: u64, backups: usize, record: &mut Value) -> io::Result<bool> {
    let (encoded, omitted) = encode(max, record)?;
    let path = dir.join("failures.jsonl");
    let mut file = private_file(&path)?;
    if file.metadata()?.len().saturating_add(encoded.len() as u64) > max {
        drop(file);
        rotate(dir, &path, backups)?;
        file = private_file(&path)?;
    }
    let meta = file.metadata()?;
    let end = meta.len();
    let oldest = if end == 0 {
        SystemTime::now()
    } else {
        meta.modified()?
    };
    if let Err(err) = file
        .write_all(&encoded)
        .and_then(|_| file.set_modified(oldest))
    {
        let _ = file.set_len(end); // avoid leaving a partial JSONL entry after a short write
        let _ = file.set_modified(oldest);
        return Err(err);
    }
    Ok(omitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_disk_allocation_includes_the_active_segment() {
        let mib = 1024 * 1024;
        assert_eq!(NODE_MAX_BYTES, 8 << 30);
        assert_eq!(
            MAX_BYTES + super::super::failure_reason::MAX_BYTES,
            NODE_MAX_BYTES
        );
        assert_eq!(DEFAULT_FILE_MIB, 896);
        assert!(valid_disk_budget(896 * mib, DEFAULT_BACKUPS));
        assert!(!valid_disk_budget(896 * mib, DEFAULT_BACKUPS + 1));
        assert!(!valid_disk_budget(897 * mib, DEFAULT_BACKUPS));
        assert!(!valid_disk_budget(NODE_MAX_BYTES, 0));
    }

    #[test]
    fn expires_the_active_and_rotated_segments_from_their_first_write() {
        let dir = tempfile::tempdir().unwrap();
        let then = SystemTime::now() - RETENTION;
        for name in ["failures.jsonl", "failures.jsonl.1"] {
            let file = private_file(&dir.path().join(name)).unwrap();
            (&file).write_all(b"old\n").unwrap();
            file.set_modified(then).unwrap();
        }
        append(dir.path(), 1024, 1, &mut json!({"request_id": 1})).unwrap();
        expire(dir.path(), 1, then + RETENTION - Duration::from_secs(2)).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        expire(dir.path(), 1, then + RETENTION + Duration::from_secs(2)).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn lowering_retention_does_not_silently_keep_or_remove_stale_segments() {
        let dir = tempfile::tempdir().unwrap();
        let seg = dir.path().join("failures.jsonl.2");
        private_file(&seg).unwrap().set_len(17).unwrap();
        assert!(check_segments(dir.path(), 17, 2).is_ok());
        assert!(check_segments(dir.path(), 16, 2).is_err());
        assert!(check_segments(dir.path(), 17, 1).is_err());
        assert_eq!(fs::metadata(seg).unwrap().len(), 17);
    }

    #[test]
    fn rotation_bounds_each_file_and_retains_only_recent_records() {
        let dir = tempfile::tempdir().unwrap();
        for id in 1..=8 {
            let mut event = json!({"request_id":id,"request_body_b64":"a".repeat(50)});
            assert!(!append(dir.path(), 128, 2, &mut event).unwrap());
        }
        for (name, expected) in [
            ("failures.jsonl", 8),
            ("failures.jsonl.1", 7),
            ("failures.jsonl.2", 6),
        ] {
            let data = fs::read(dir.path().join(name)).unwrap();
            assert!(data.len() <= 128);
            assert_eq!(
                serde_json::from_slice::<Value>(&data).unwrap()["request_id"],
                expected
            );
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn rotation_keeps_a_recently_read_backup_without_extending_its_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let numbered = |i| dir.path().join(format!("failures.jsonl.{i}"));
        for id in 1..=10 {
            append(dir.path(), 10, 9, &mut json!({"id": id})).unwrap();
        }
        let now = SystemTime::now();
        for i in 1..=9 {
            let first = now - Duration::from_secs(i * 60);
            let used = if i == 9 { now } else { first };
            private_file(&numbered(i))
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(first).set_accessed(used))
                .unwrap();
        }
        append(dir.path(), 10, 9, &mut json!({"id": 11})).unwrap();
        assert!(!numbered(9).exists());
        assert_eq!(fs::read(numbered(8)).unwrap(), b"{\"id\":1}\n");
        assert_eq!(fs::read(numbered(7)).unwrap(), b"{\"id\":4}\n");
        expire(dir.path(), 9, now + RETENTION - Duration::from_secs(510)).unwrap();
        assert!(!numbered(8).exists());
        assert!(numbered(7).exists());
    }

    #[test]
    fn record_larger_than_a_segment_keeps_metadata_without_part_of_the_body() {
        let dir = tempfile::tempdir().unwrap();
        let mut event = json!({"request_id":"big","request_body_b64":"a".repeat(300)});
        assert!(append(dir.path(), 128, 0, &mut event).unwrap());
        let data = fs::read(dir.path().join("failures.jsonl")).unwrap();
        let line: Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(line["request_id"], "big");
        assert_eq!(line["request_body_capture"], "record_over_limit");
        assert!(line.get("request_body_b64").is_none());
    }
}

fn encode(max: u64, record: &mut Value) -> io::Result<(Vec<u8>, bool)> {
    let mut encoded = serde_json::to_vec(record)?;
    let omitted = encoded.len() as u64 >= max;
    if omitted {
        for name in PARTS {
            if record
                .as_object_mut()
                .unwrap()
                .remove(&format!("{name}_body_b64"))
                .is_some()
            {
                record[format!("{name}_body_capture")] = json!("record_over_limit");
            }
        }
        encoded = serde_json::to_vec(record)?;
        if encoded.len() as u64 >= max {
            return Err(io::Error::other("failure log record exceeds limit"));
        }
    }
    encoded.push(b'\n');
    Ok((encoded, omitted))
}
