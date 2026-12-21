//! Bounded asynchronous diagnostic records with optional private seven-day files.
mod files;
pub const MAX_BYTES: u64 = 1 << 30;
use crate::{
    error::ApiError,
    protocol::{Api, failure_reason as summary},
};
use http::HeaderMap;
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    sync::{
        LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

static WRITTEN: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static ERRORS: AtomicU64 = AtomicU64::new(0);
static PRUNED_FILES: AtomicU64 = AtomicU64::new(0);
static PRUNED_BYTES: AtomicU64 = AtomicU64::new(0);
static PERSISTENT: AtomicBool = AtomicBool::new(false);
static AVAILABLE: AtomicBool = AtomicBool::new(false);
const MAX_MIB_ENV: &str = "SHIM_FAILURE_REASON_MAX_MIB";
const MIB: u64 = 1 << 20;
static DISK_BUDGET: LazyLock<Option<u64>> = LazyLock::new(|| {
    std::env::var_os(MAX_MIB_ENV).map_or(Some(MAX_BYTES), |value| {
        let value = value.to_str()?;
        if !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mib: u64 = value.parse().ok()?;
        (1..=MAX_BYTES / MIB).contains(&mib).then(|| mib * MIB)
    })
});
static QUEUE: LazyLock<mpsc::SyncSender<Value>> = LazyLock::new(|| {
    let (sender, receiver) = mpsc::sync_channel::<Value>(256);
    let shared = std::env::var_os("SHIM_SHARED_DIAGNOSTIC_DIR").is_some();
    let directory = std::env::var_os("SHIM_FAILURE_REASON_DIR");
    PERSISTENT.store(shared || directory.is_some(), Ordering::Relaxed);
    let _ = std::thread::Builder::new()
        .name("shim-failure-reasons".into())
        .spawn(move || {
            let pool = super::shared_diagnostics::Pool::configured("reasons");
            let mut writer = match *DISK_BUDGET {
                _ if shared => Ok(None),
                Some(max_bytes) => directory
                    .map(|d| files::Writer::new(d.into(), max_bytes))
                    .transpose(),
                None => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{MAX_MIB_ENV} must be a decimal integer from 1 to {}",
                        MAX_BYTES / MIB
                    ),
                )),
            };
            AVAILABLE.store(pool.is_ok() && writer.is_ok(), Ordering::Relaxed);
            if let Err(error) = &writer {
                eprintln!("Shim failure reason writer unavailable: {error}");
            }
            loop {
                let value = match receiver.recv_timeout(Duration::from_secs(30)) {
                    Ok(value) => value,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Ok(Some(p)) = &pool {
                            if p.write(None).is_err() {
                                ERRORS.fetch_add(1, Ordering::Relaxed);
                                AVAILABLE.store(false, Ordering::Relaxed);
                            }
                        } else if let Ok(Some(writer)) = &mut writer
                            && writer.prune(files::now(), 0).is_err()
                        {
                            ERRORS.fetch_add(1, Ordering::Relaxed);
                            AVAILABLE.store(false, Ordering::Relaxed);
                        }
                        continue;
                    }
                };
                if shared {
                    let mut batch = super::shared_diagnostics::Batch::default();
                    for item in std::iter::once(value).chain(receiver.try_iter()).take(32) {
                        match serde_json::to_vec(&item) {
                            Ok(mut line) => {
                                line.push(b'\n');
                                batch.push(line);
                            }
                            Err(_) => {
                                ERRORS.fetch_add(1, Ordering::Relaxed);
                                DROPPED.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        if batch.full() {
                            break;
                        }
                    }
                    let count = batch.len();
                    let success = if let Ok(Some(p)) = &pool {
                        batch.flush(p, &WRITTEN, &ERRORS)
                    } else {
                        ERRORS.fetch_add(count, Ordering::Relaxed);
                        false
                    };
                    AVAILABLE.store(success, Ordering::Relaxed);
                    if !success {
                        DROPPED.fetch_add(count, Ordering::Relaxed);
                    }
                    continue;
                }
                let mut line = Vec::new();
                let encoded = serde_json::to_writer(&mut line, &value);
                line.push(b'\n');
                let success = encoded.is_ok()
                    && match &mut writer {
                        Ok(Some(writer)) => writer.append(&line, files::now()).is_ok(),
                        Ok(None) => {
                            let mut output = b"[shim failure] ".to_vec();
                            output.extend(line);
                            std::io::stderr().lock().write_all(&output).is_ok()
                        }
                        Err(_) => false,
                    };
                AVAILABLE.store(success, Ordering::Relaxed);
                if success {
                    WRITTEN.fetch_add(1, Ordering::Relaxed);
                } else {
                    ERRORS.fetch_add(1, Ordering::Relaxed);
                    DROPPED.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
    sender
});

pub fn initialize() {
    LazyLock::force(&QUEUE);
}
pub fn metrics() -> String {
    format!(
        "shim_failure_reason_written_total {}\nshim_failure_reason_dropped_total {}\nshim_failure_reason_write_errors_total {}\nshim_failure_reason_pruned_files_total {}\nshim_failure_reason_pruned_bytes_total {}\nshim_failure_reason_persistent {}\nshim_failure_reason_writer_available {}\nshim_failure_reason_retention_seconds {}\nshim_failure_reason_max_bytes {}\n",
        WRITTEN.load(Ordering::Relaxed),
        DROPPED.load(Ordering::Relaxed),
        ERRORS.load(Ordering::Relaxed),
        PRUNED_FILES.load(Ordering::Relaxed),
        PRUNED_BYTES.load(Ordering::Relaxed),
        u8::from(PERSISTENT.load(Ordering::Relaxed)),
        u8::from(AVAILABLE.load(Ordering::Relaxed)),
        files::RETENTION_SECONDS,
        if std::env::var_os("SHIM_SHARED_DIAGNOSTIC_DIR").is_some() {
            super::shared_diagnostics::CAP
        } else {
            DISK_BUDGET.unwrap_or(0)
        },
    )
}
pub struct Context {
    pub stage: &'static str,
    pub reason: Option<Value>,
    pub http_status: Option<u16>,
    upstream_status: Option<u16>,
    upstream_request_id: Option<String>,
    correlation: Value,
    request_shape: Option<Value>,
    upstream_request_shape: Option<Value>,
}
impl Context {
    pub fn new(headers: &HeaderMap) -> Self {
        let mut correlation = serde_json::Map::new();
        for name in [
            "x-request-id",
            "x-new-api-request-id",
            "x-oneapi-request-id",
            "x-correlation-id",
        ] {
            if let Some(id) = headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .and_then(summary::identifier)
            {
                correlation.insert(name.into(), json!(id));
            }
        }
        Self {
            stage: "admission",
            reason: None,
            http_status: None,
            upstream_status: None,
            upstream_request_id: None,
            correlation: Value::Object(correlation),
            request_shape: None,
            upstream_request_shape: None,
        }
    }
    pub fn received(&mut self, body: &Value, api: Api, typed_chat: bool) {
        self.request_shape = Some(crate::protocol::request_shape::snapshot(
            body, api, typed_chat,
        ));
    }
    pub fn prepared(&mut self, body: &Value, api: Api, typed_chat: bool) {
        self.upstream_request_shape = Some(crate::protocol::request_shape::snapshot(
            body, api, typed_chat,
        ));
    }
    pub fn local(&mut self, error: &ApiError) {
        self.reason = Some(summary::local(error));
    }
    pub fn upstream_headers(&mut self, status: u16, headers: &HeaderMap) {
        self.upstream_status = Some(status);
        self.upstream_request_id = headers
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .and_then(summary::identifier)
            .map(str::to_owned);
    }
    pub fn upstream_body(&mut self, raw: &[u8], api: Api) {
        self.reason = Some(match serde_json::from_slice(raw) {
            Ok(value) => summary::upstream(&value, api),
            Err(_) => {
                json!({"code":"unparseable_upstream_error","message":"Upstream error body was not valid JSON or exceeded the existing 64 KiB read limit."})
            }
        });
    }
    pub fn emit(&self, id: &str, path: &str, model: &str, status: u16, duration_ms: u128) {
        let reason = self.reason.clone().unwrap_or_else(
            || json!({"code":if status==499{"request_cancelled"}else{"unknown_failure"}}),
        );
        let record = json!({"schema_version":1,"event":"shim_failure","timestamp":chrono::Utc::now().to_rfc3339(),
            "request_id":id,"correlation_ids":self.correlation,"path":path,
            "model":summary::identifier(model),"stage":self.stage,"status":status,
            "http_status":self.http_status.unwrap_or(status),
            "upstream_status":self.upstream_status,"upstream_request_id":self.upstream_request_id,
            "duration_ms":duration_ms,"error":reason,"request_body_recorded":false,
            "request_shape":self.request_shape,"upstream_request_shape":self.upstream_request_shape});
        if QUEUE.try_send(record).is_err() {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }
}
