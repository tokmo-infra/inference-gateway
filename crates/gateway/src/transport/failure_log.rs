//! Node-local failure capture. Never perform disk I/O on a request task.
use super::budget::{Budget, Reservation};
use axum::body::Bytes;
use fs2::FileExt;
use http::HeaderMap;
use serde_json::{Map, Value, json};
use std::sync::mpsc;
use std::{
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

pub const SHARED_GIB: u64 = 40;
pub const EXCLUSIVE_GIB: u64 = 64;
const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
const DISK_LIMIT_BYTES: u64 = SHARED_GIB * 1024 * 1024 * 1024;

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
}

pub struct Record {
    metadata: Value,
    request: Option<(Bytes, Reservation)>,
    upstream: Option<Bytes>,
}

impl Record {
    pub fn new(id: &str, path: &str, source: &str, headers: &HeaderMap) -> Self {
        let headers: Map<String, Value> = HEADERS
            .iter()
            .filter_map(|name| {
                let values: Vec<_> = headers
                    .get_all(*name)
                    .iter()
                    .take(4)
                    .filter_map(|v| v.to_str().ok())
                    .map(|v| v.chars().take(512).collect::<String>())
                    .collect();
                (!values.is_empty()).then(|| (name.to_string(), json!(values)))
            })
            .collect();
        Self {
            metadata: json!({"schema_version":1,"layer":"rust_gateway","request_id":id,"method":"POST",
                "path":path,"source":source,"request_headers":headers,"request_body_capture":"not_read"}),
            request: None,
            upstream: None,
        }
    }
    pub fn put(&mut self, name: &str, value: Value) {
        self.metadata[name] = value;
    }
    pub fn stage(&mut self, stage: &str) {
        self.put("stage", json!(stage));
    }
    pub fn error(&mut self, e: &crate::error::ApiError) {
        self.put(
            "error",
            json!({"code": e.code, "message": e.message, "param": e.param}),
        );
    }
    pub fn upstream_body(&mut self, raw: Vec<u8>, clipped: bool) {
        self.put("upstream_body_bytes", json!(raw.len()));
        self.put(
            "upstream_body_capture",
            json!(if clipped { "over_limit" } else { "pending" }),
        );
        if !clipped {
            self.upstream = Some(Bytes::from(raw));
        }
    }
    fn materialize(&mut self) {
        for (name, bytes) in [
            ("request", self.request.as_ref().map(|(b, _)| b)),
            ("upstream", self.upstream.as_ref()),
        ] {
            let Some(raw) = bytes else { continue };
            let (status, value) = match serde_json::from_slice::<Value>(raw) {
                Ok(value) => ("captured", Some(value)),
                Err(_) => ("invalid_or_non_json", None),
            };
            self.metadata[format!("{name}_body_capture")] = json!(status);
            if let Some(value) = value {
                self.metadata[format!("{name}_body")] = value;
            }
        }
        redact(&mut self.metadata);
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

fn redact(v: &mut Value) {
    match v {
        Value::Object(fields) => {
            for (key, value) in fields {
                let normalized = key.to_ascii_lowercase().replace(['-', '_'], "");
                if matches!(
                    normalized.as_str(),
                    "authorization"
                        | "proxyauthorization"
                        | "cookie"
                        | "setcookie"
                        | "token"
                        | "apikey"
                        | "xapikey"
                        | "xtokmocallerkey"
                        | "password"
                        | "credentials"
                        | "privatekey"
                ) || [
                    "apikey",
                    "accesstoken",
                    "refreshtoken",
                    "authtoken",
                    "secret",
                    "signature",
                    "password",
                ]
                .iter()
                .any(|suffix| normalized.ends_with(suffix))
                {
                    *value = json!("[redacted]");
                } else {
                    redact(value);
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(redact),
        Value::String(s) if s.starts_with("https://") || s.starts_with("http://") => {
            let outside = s.split(['?', '#']).next().unwrap();
            let rest = outside.split_once("://").unwrap().1;
            if rest.split('/').next().unwrap().contains('@') {
                *s = "[redacted URL credentials]".into();
            } else if outside.len() != s.len() {
                s.truncate(outside.len());
            }
        }
        _ => {}
    }
}

impl FailureLog {
    pub fn start(
        dir: PathBuf,
        node: String,
        max_body: usize,
        max_memory: usize,
        max_file: u64,
        backups: usize,
        exclusive: bool,
    ) -> io::Result<Self> {
        let disk_limit = if exclusive {
            EXCLUSIVE_GIB * 1024 * 1024 * 1024
        } else {
            DISK_LIMIT_BYTES
        };
        if !valid_disk_budget(max_file, backups, disk_limit) {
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
        let counters = Arc::new(Counters::default());
        let worker = counters.clone();
        let (sender, receiver) = mpsc::sync_channel::<Record>(64);
        std::thread::Builder::new()
            .name("shim-failure-log".into())
            .spawn(move || {
                let _lock = lock;
                if expire(&dir, backups, SystemTime::now()).is_err() {
                    worker.errors.fetch_add(1, Ordering::Relaxed);
                }
                loop {
                    let mut record = match receiver.recv_timeout(Duration::from_secs(30)) {
                        Ok(record) => record,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if expire(&dir, backups, SystemTime::now()).is_err() {
                                worker.errors.fetch_add(1, Ordering::Relaxed);
                            }
                            continue;
                        }
                    };
                    record.put("node", json!(node));
                    record.materialize();
                    match expire(&dir, backups, SystemTime::now())
                        .and_then(|_| append(&dir, max_file, backups, &mut record.metadata))
                    {
                        Ok(false) => {
                            worker.written.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(true) => {
                            worker.written.fetch_add(1, Ordering::Relaxed);
                            worker.omitted.fetch_add(1, Ordering::Relaxed);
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
        })
    }
    pub fn capture(&self, record: &mut Record, raw: &Bytes) {
        record.put("request_body_bytes", json!(raw.len()));
        if raw.len() > self.max_body {
            record.put("request_body_capture", json!("over_limit"));
        } else {
            let mut reservation = self.budget.reservation();
            if reservation.resize(raw.len()).is_ok() {
                record.request = Some((raw.clone(), reservation));
                return;
            }
            record.put("request_body_capture", json!("memory_limit"));
        }
        self.counters.omitted.fetch_add(1, Ordering::Relaxed);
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
            "shim_failure_log_written_total {}\nshim_failure_log_dropped_total {}\nshim_failure_log_write_errors_total {}\nshim_failure_log_omitted_bodies_total {}\n",
            self.counters.written.load(Ordering::Relaxed),
            self.counters.dropped.load(Ordering::Relaxed),
            self.counters.errors.load(Ordering::Relaxed),
            self.counters.omitted.load(Ordering::Relaxed)
        )
    }
}

fn valid_disk_budget(max_file: u64, backups: usize, disk_limit: u64) -> bool {
    max_file != 0 && backups <= 31 && max_file <= disk_limit / (backups as u64 + 1)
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
fn expire(dir: &Path, backups: usize, now: SystemTime) -> io::Result<()> {
    for i in 0..=backups {
        let path = if i == 0 {
            dir.join("failures.jsonl")
        } else {
            dir.join(format!("failures.jsonl.{i}"))
        };
        match fs::symlink_metadata(&path) {
            Ok(meta)
                if meta.is_file()
                    && now
                        .duration_since(meta.modified()?)
                        .is_ok_and(|age| age >= RETENTION) =>
            {
                fs::remove_file(path)?
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn append(dir: &Path, max: u64, backups: usize, record: &mut Value) -> io::Result<bool> {
    let mut encoded = serde_json::to_vec(record)?;
    let omitted = encoded.len() as u64 >= max;
    if omitted {
        for name in ["request", "upstream"] {
            if record
                .as_object_mut()
                .unwrap()
                .remove(&format!("{name}_body"))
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
    let path = dir.join("failures.jsonl");
    let numbered = |i| dir.join(format!("failures.jsonl.{i}"));
    let mut file = private_file(&path)?;
    if file.metadata()?.len().saturating_add(encoded.len() as u64) > max {
        drop(file);
        for i in (1..backups).rev() {
            match fs::rename(numbered(i), numbered(i + 1)) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        if backups == 0 {
            fs::remove_file(&path)?;
        } else {
            fs::rename(&path, numbered(1))?;
        }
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
        assert!(valid_disk_budget(5120 * mib, 7, DISK_LIMIT_BYTES));
        assert!(!valid_disk_budget(5120 * mib, 8, DISK_LIMIT_BYTES));
        assert!(!valid_disk_budget(5121 * mib, 7, DISK_LIMIT_BYTES));
        assert!(valid_disk_budget(8192 * mib, 7, EXCLUSIVE_GIB * 1024 * mib));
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
            let mut event = json!({"request_id":id,"request_body":{"input":"a".repeat(50)}});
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
    fn record_larger_than_a_segment_keeps_metadata_without_part_of_the_body() {
        let dir = tempfile::tempdir().unwrap();
        let mut event = json!({"request_id":"big","request_body":{"input":"a".repeat(300)}});
        assert!(append(dir.path(), 128, 0, &mut event).unwrap());
        let data = fs::read(dir.path().join("failures.jsonl")).unwrap();
        let line: Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(line["request_id"], "big");
        assert_eq!(line["request_body_capture"], "record_over_limit");
        assert!(line.get("request_body").is_none());
    }
}
