//! V1 usage ledger; the inference path never waits for disk.
use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{
            AtomicU64,
            Ordering::{Acquire, Relaxed, Release},
        },
        mpsc,
    },
};

#[derive(Clone, Default)]
pub struct Usage {
    pub prompt: Option<u64>,
    pub cached: Option<u64>,
    pub completion: Option<u64>,
    pub reasoning: Option<u64>,
    pub up_id: Option<String>,
}
impl Usage {
    pub fn observe(&mut self, event: &Value) {
        let value = event
            .get("response")
            .or_else(|| event.get("message"))
            .unwrap_or(event);
        if let Some(id) = value["id"].as_str().filter(|s| {
            !s.is_empty()
                && s.len() <= 256
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        }) {
            self.up_id = Some(id.into());
        }
        let u = &value["usage"];
        let count = |keys: &[&str]| keys.iter().find_map(|key| u[*key].as_u64());
        let cache_read = count(&["cache_read_input_tokens"]);
        let cache_created = count(&["cache_creation_input_tokens"]);
        let prompt = count(&["prompt_tokens", "input_tokens"]).map(|n| {
            n.saturating_add(cache_read.unwrap_or(0))
                .saturating_add(cache_created.unwrap_or(0))
        });
        self.prompt = prompt.or(self.prompt);
        self.cached = u
            .pointer("/prompt_tokens_details/cached_tokens")
            .or_else(|| u.pointer("/input_tokens_details/cached_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| count(&["prompt_cache_hit_tokens", "cached_tokens"]))
            .or(cache_read)
            .or(self.cached);
        self.completion = count(&["completion_tokens", "output_tokens"]).or(self.completion);
        self.reasoning = u
            .pointer("/completion_tokens_details/reasoning_tokens")
            .or_else(|| u.pointer("/output_tokens_details/reasoning_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| count(&["reasoning_tokens"]))
            .or(self.reasoning);
    }
    pub fn seen(&self) -> bool {
        [self.prompt, self.cached, self.completion, self.reasoning]
            .iter()
            .any(Option::is_some)
    }
}
#[derive(Default)]
struct Counters {
    pending: AtomicU64,
    written: AtomicU64,
    tls_written: AtomicU64,
    tls_errors: AtomicU64,
    errors: AtomicU64,
    dropped: AtomicU64,
}
pub struct Ledger {
    sender: Option<mpsc::SyncSender<Value>>,
    counters: Arc<Counters>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Ledger {
    pub fn start(dir: PathBuf) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<Value>(8192);
        let counters = Arc::new(Counters::default());
        let worker = counters.clone();
        let thread = std::thread::Builder::new()
            .name("shim-usage-ledger".into())
            .spawn(move || {
                while let Ok(v) = receiver.recv() {
                    let tls = v.get("listener").and_then(Value::as_str) == Some("tls");
                    match append(&dir, &v) {
                        Ok(()) => {
                            if tls {
                                worker.tls_written.fetch_add(1, Relaxed);
                            }
                            worker.written.fetch_add(1, Relaxed);
                        }
                        Err(_) => {
                            if tls {
                                worker.tls_errors.fetch_add(1, Relaxed);
                            }
                            worker.errors.fetch_add(1, Relaxed);
                        }
                    }
                    worker.pending.fetch_sub(1, Release);
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            counters,
            thread: Some(thread),
        })
    }
    pub fn submit(&self, v: Value) {
        self.counters.pending.fetch_add(1, Relaxed);
        if self.sender.as_ref().unwrap().try_send(v).is_err() {
            self.counters.dropped.fetch_add(1, Relaxed);
            self.counters.pending.fetch_sub(1, Release);
        }
    }
    pub fn tls_writes(&self) -> (u64, u64) {
        (
            self.counters.tls_written.load(Relaxed),
            self.counters.tls_errors.load(Relaxed),
        )
    }
    pub fn metrics(&self) -> String {
        format!(
            "shim_ledger_pending_records {}\ntokmo_shim_ledger_records_total {}\ntokmo_shim_ledger_write_errors_total {}\nshim_ledger_dropped_total {}\n",
            self.counters.pending.load(Acquire),
            self.counters.written.load(Relaxed),
            self.counters.errors.load(Relaxed),
            self.counters.dropped.load(Relaxed)
        )
    }
}
impl Drop for Ledger {
    fn drop(&mut self) {
        drop(self.sender.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
pub fn timestamp() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.
}
fn append(dir: &Path, v: &Value) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.permissions().mode() & 0o027 != 0
    {
        return Err(io::Error::other("unsafe ledger directory"));
    }
    let day = (chrono::Utc::now() + chrono::Duration::hours(8)).format("%Y%m%d");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o640)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(format!("usage-{day}.jsonl")))?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.nlink() != 1
        || meta.permissions().mode() & 0o037 != 0
    {
        return Err(io::Error::other("unsafe ledger file"));
    }
    fs2::FileExt::try_lock_exclusive(&file)?;
    let end = file.metadata()?.len();
    let mut line = serde_json::to_vec(v)?;
    line.push(b'\n');
    if let Err(e) = file.write_all(&line) {
        let _ = file.set_len(end);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod drain_tests {
    use super::*;

    #[test]
    fn pending_includes_queued_rows_and_excludes_rejected_submissions() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let counters = Arc::new(Counters::default());
        let ledger = Ledger {
            sender: Some(sender),
            counters: counters.clone(),
            thread: None,
        };
        ledger.submit(Value::Null);
        ledger.submit(Value::Null);
        assert_eq!(counters.pending.load(Acquire), 1);
        assert_eq!(counters.dropped.load(Relaxed), 1);
        drop(receiver);
        ledger.submit(Value::Null);
        assert_eq!(counters.pending.load(Acquire), 1);
        assert_eq!(counters.dropped.load(Relaxed), 2);
    }

    #[test]
    fn joined_writer_accounts_for_every_accepted_record_even_on_error() {
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        for (path, expect_ok) in [
            (tmp.path().to_owned(), true),
            (tmp.path().join("missing"), false),
        ] {
            let ledger = Ledger::start(path).unwrap();
            let counters = ledger.counters.clone();
            for n in 0..64 {
                ledger.submit(Value::from(n));
            }
            drop(ledger);
            assert_eq!(counters.pending.load(Acquire), 0);
            assert_eq!(
                counters.written.load(Relaxed),
                if expect_ok { 64 } else { 0 }
            );
            assert_eq!(
                counters.errors.load(Relaxed),
                if expect_ok { 0 } else { 64 }
            );
            assert_eq!(counters.dropped.load(Relaxed), 0);
        }
    }
}

#[cfg(test)]
mod tls_monitor_tests {
    use super::*;
    #[test]
    fn count_actual_writes_and_errors_for_tls_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let ledger = Ledger::start(dir.clone()).unwrap();
        let until = |expected| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while ledger.counters.pending.load(Acquire) != 0 || ledger.tls_writes() != expected {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let send = || {
            for listener in ["plain", "tls"] {
                ledger.submit(serde_json::json!({"listener":listener}));
            }
        };
        send();
        until((1, 0));
        fs::rename(&dir, tmp.path().join("detached")).unwrap();
        send();
        until((1, 1));
        assert!(
            ledger
                .metrics()
                .contains("tokmo_shim_ledger_write_errors_total 2\n")
        );
    }
}
