//! V1 usage ledger. A dedicated writer handles disk I/O off the request path.
use crate::protocol::Api;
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
    saw_usage: bool,
}
impl Usage {
    pub fn observe(&mut self, event: &Value, api: Api) {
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
        if !u.is_object() {
            return;
        }
        self.saw_usage = true;
        let count = |key: &str| u[key].as_u64();
        let (input, output, details, fallback_input, fallback_output, fallback_details) =
            if api == Api::Responses {
                (
                    "input_tokens",
                    "output_tokens",
                    "input_tokens_details",
                    "prompt_tokens",
                    "completion_tokens",
                    "prompt_tokens_details",
                )
            } else {
                (
                    "prompt_tokens",
                    "completion_tokens",
                    "prompt_tokens_details",
                    "input_tokens",
                    "output_tokens",
                    "input_tokens_details",
                )
            };
        let cache_read = count("cache_read_input_tokens");
        let prompt = count(input).or_else(|| count(fallback_input)).map(|n| {
            if api == Api::Messages {
                n.saturating_add(cache_read.unwrap_or(0))
                    .saturating_add(count("cache_creation_input_tokens").unwrap_or(0))
            } else {
                n
            }
        });
        // Usage events carry cumulative totals. Keep the highest value seen per field.
        self.prompt = self.prompt.max(prompt);
        self.cached = self.cached.max(
            u[details]["cached_tokens"]
                .as_u64()
                .or_else(|| u[fallback_details]["cached_tokens"].as_u64())
                .or_else(|| count("prompt_cache_hit_tokens"))
                .or_else(|| count("cached_tokens"))
                .or(cache_read),
        );
        self.completion = self
            .completion
            .max(count(output).or_else(|| count(fallback_output)));
        self.reasoning = self
            .reasoning
            .max(u["completion_tokens_details"]["reasoning_tokens"].as_u64())
            .max(u["output_tokens_details"]["reasoning_tokens"].as_u64())
            .max(count("reasoning_tokens"));
    }
    pub fn seen(&self) -> bool {
        self.saw_usage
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
    // Compatible ingress generations append to the same local daily ledger during
    // drain. Only the dedicated ledger thread waits; an abandoned lock cannot
    // stall shutdown indefinitely. Do not retry a write once it has started.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => break,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
                && std::time::Instant::now() < until => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            Err(e) => return Err(e),
        }
    }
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
    fn overlapping_generations_append_once_to_the_same_daily_file() {
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        append(tmp.path(), &Value::from(0)).unwrap();
        let path = fs::read_dir(tmp.path()).unwrap().next().unwrap().unwrap().path();
        let held = fs::File::open(&path).unwrap();
        fs2::FileExt::lock_exclusive(&held).unwrap();
        let a = Ledger::start(tmp.path().into()).unwrap();
        let b = Ledger::start(tmp.path().into()).unwrap();
        for n in 1..=300 {
            (if n % 2 == 0 { &a } else { &b }).submit(Value::from(n));
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        drop(held);
        drop((a, b));
        let mut rows: Vec<u64> = fs::read_to_string(path).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        rows.sort_unstable();
        assert_eq!(rows, (0..=300).collect::<Vec<_>>());
    }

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

#[cfg(test)]
mod observed_usage_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cumulative_usage_is_neither_summed_nor_overwritten_by_a_partial_tail() {
        let mut usage = Usage::default();
        usage.observe(&json!({"usage":null}), Api::Chat);
        assert!(!usage.seen());
        usage.observe(
            &json!({"usage":{"prompt_tokens":10,"completion_tokens":4,
            "completion_tokens_details":{"reasoning_tokens":1},"reasoning_tokens":2}}),
            Api::Chat,
        );
        for _ in 0..2 {
            usage.observe(
                &json!({"usage":{"completion_tokens":1,"reasoning_tokens":1}}),
                Api::Chat,
            );
        }
        assert!(usage.seen());
        assert_eq!(
            (usage.prompt, usage.completion, usage.reasoning),
            (Some(10), Some(4), Some(2))
        );
        assert_eq!(usage.cached, None);
    }
}
