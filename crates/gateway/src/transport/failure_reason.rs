//! Small asynchronous diagnostic records; persistence belongs to journald.
use crate::{
    error::ApiError,
    protocol::{Api, failure_reason as summary},
};
use http::HeaderMap;
use serde_json::{Value, json};
use std::{
    io::Write,
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

static WRITTEN: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static ERRORS: AtomicU64 = AtomicU64::new(0);
static QUEUE: LazyLock<mpsc::SyncSender<Value>> = LazyLock::new(|| {
    let (sender, receiver) = mpsc::sync_channel::<Value>(256);
    let _ = std::thread::Builder::new()
        .name("shim-failure-reasons".into())
        .spawn(move || {
            for value in receiver {
                let mut line = b"[shim failure] ".to_vec();
                let encoded = serde_json::to_writer(&mut line, &value);
                line.push(b'\n');
                if encoded.is_ok() && std::io::stderr().lock().write_all(&line).is_ok() {
                    WRITTEN.fetch_add(1, Ordering::Relaxed);
                } else {
                    ERRORS.fetch_add(1, Ordering::Relaxed);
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
        "shim_failure_reason_written_total {}\nshim_failure_reason_dropped_total {}\nshim_failure_reason_write_errors_total {}\n",
        WRITTEN.load(Ordering::Relaxed),
        DROPPED.load(Ordering::Relaxed),
        ERRORS.load(Ordering::Relaxed)
    )
}
pub struct Context {
    pub stage: &'static str,
    pub reason: Option<Value>,
    pub http_status: Option<u16>,
    upstream_status: Option<u16>,
    upstream_request_id: Option<String>,
    correlation: Value,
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
        }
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
            "duration_ms":duration_ms,"error":reason,"request_body_recorded":false});
        if QUEUE.try_send(record).is_err() {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }
}
