//! Per-request accounting for the optional legacy TLS management surface.
use super::ledger::Usage;
use crate::error::ApiError;
use std::{
    collections::BTreeMap,
    fmt::Write,
    sync::{Arc, Mutex},
};

pub struct Metrics {
    limit: usize,
    state: Mutex<State>,
}
#[derive(Default, Clone)]
struct State {
    live: BTreeMap<String, Live>,
    reserved: usize,
    peak: usize,
    rejected: Counts<2>,
    gone: Counts<2>,
    requests: Counts<4>,
    sources: Counts<3>,
    tokens: Counts<4>,
}
type Counts<const N: usize> = BTreeMap<[String; N], u64>;
#[derive(Default, Clone, Copy)]
struct Live {
    pending: usize,
    queued: usize,
    inflight: usize,
}
fn add<const N: usize>(rows: &mut Counts<N>, labels: [&str; N], n: u64) {
    let v = rows.entry(labels.map(str::to_owned)).or_default();
    *v = v.saturating_add(n);
}
fn header(out: &mut String, name: &str, ty: &str, help: &str) {
    writeln!(
        out,
        "# HELP tokmo_shim_{name} {help}\n# TYPE tokmo_shim_{name} {ty}"
    )
    .unwrap();
}
fn counters<const N: usize>(
    out: &mut String,
    name: &str,
    help: &str,
    keys: [&str; N],
    rows: &Counts<N>,
) {
    header(out, name, "counter", help);
    for (labels, n) in rows {
        write!(out, "tokmo_shim_{name}{{").unwrap();
        for (i, (key, label)) in keys.iter().zip(labels).enumerate() {
            if i != 0 {
                out.push(',');
            }
            let value = label
                .replace('\\', "\\\\")
                .replace('\n', "\\n")
                .replace('"', "\\\"");
            write!(out, "{key}=\"{value}\"").unwrap();
        }
        writeln!(out, "}} {n}").unwrap();
    }
}
impl Metrics {
    pub fn new(mib: &str) -> Result<Arc<Self>, &'static str> {
        let bytes = mib
            .parse::<f64>()
            .map_err(|_| "invalid SHIM_BODY_BUDGET_MB")?
            * 1048576.;
        if !(0.0..usize::MAX as f64).contains(&bytes) || bytes > 0. && bytes < 1. {
            return Err("invalid SHIM_BODY_BUDGET_MB");
        }
        Ok(Arc::new(Self {
            limit: bytes as usize,
            state: Mutex::default(),
        }))
    }
    pub(super) fn too_large(&self, length: u64) -> bool {
        self.limit != 0 && length > self.limit as u64
    }
    pub(super) fn reject(&self, caller: &str, reason: &str) {
        add(
            &mut self.state.lock().unwrap().rejected,
            [caller, reason],
            1,
        );
    }
    pub(super) fn models(&self, caller: &str) {
        add(
            &mut self.state.lock().unwrap().requests,
            [caller, "-", "models", "2xx"],
            1,
        );
    }
    pub(super) fn admit(self: &Arc<Self>, caller: &str) -> Request {
        self.state
            .lock()
            .unwrap()
            .live
            .entry(caller.to_owned())
            .or_default()
            .pending += 1;
        Request {
            metrics: self.clone(),
            caller: caller.into(),
            reserved: 0,
            phase: Phase::Body,
            unexpected_status: false,
        }
    }
    pub fn render<'a>(&self, out: &mut String, configured: impl Iterator<Item = &'a str>) {
        let mut s = self.state.lock().unwrap().clone();
        for c in configured {
            s.live.entry(c.to_owned()).or_default();
        }
        for (name, help, value) in [
            (
                "caller_pending",
                "Admitted TLS requests, including uploads, waiters and active requests.",
                (|l: &Live| l.pending) as fn(&Live) -> usize,
            ),
            (
                "caller_queued",
                "TLS requests waiting for a caller execution slot.",
                |l| l.queued,
            ),
            (
                "caller_inflight",
                "TLS requests holding caller execution admission.",
                |l| l.inflight,
            ),
        ] {
            header(out, name, "gauge", help);
            for (c, l) in &s.live {
                // The registry restricts caller identifiers to ASCII [a-zA-Z0-9._-].
                writeln!(out, "tokmo_shim_{name}{{caller=\"{c}\"}} {}", value(l)).unwrap();
            }
        }
        for (name, help, v) in [
            (
                "body_budget_bytes",
                "TLS request body admission budget in bytes (zero is unlimited).",
                self.limit,
            ),
            (
                "body_reserved_bytes",
                "Bytes reserved for admitted TLS request bodies.",
                s.reserved,
            ),
            (
                "body_reserved_peak_bytes",
                "Peak TLS request body reservation since start.",
                s.peak,
            ),
        ] {
            header(out, name, "gauge", help);
            writeln!(out, "tokmo_shim_{name} {v}").unwrap();
        }
        counters(
            out,
            "caller_rejected_total",
            "TLS requests rejected locally.",
            ["caller", "reason"],
            &s.rejected,
        );
        counters(
            out,
            "caller_requests_total",
            "Completed TLS proxy attempts and local model listings.",
            ["caller", "model", "api", "result"],
            &s.requests,
        );
        counters(
            out,
            "caller_usage_src_total",
            "Usage source of completed TLS proxy attempts.",
            ["caller", "api", "usage_src"],
            &s.sources,
        );
        counters(
            out,
            "caller_tokens_total",
            "Tokens observed in upstream usage on TLS proxy attempts.",
            ["caller", "model", "api", "kind"],
            &s.tokens,
        );
        counters(
            out,
            "caller_client_gone_total",
            "TLS requests cancelled before completion, by stage.",
            ["caller", "stage"],
            &s.gone,
        );
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Body,
    Queue,
    Prepare,
    Upstream,
    Stream,
}
impl Phase {
    fn active(self) -> bool {
        matches!(self, Self::Prepare | Self::Upstream | Self::Stream)
    }
}
pub(super) struct Request {
    metrics: Arc<Metrics>,
    caller: String,
    reserved: usize,
    phase: Phase,
    unexpected_status: bool,
}
impl Request {
    pub(super) fn read_bytes(&mut self, length: usize) -> Result<(), ApiError> {
        if length > self.reserved {
            self.resize(length, true)?;
        }
        Ok(())
    }
    pub(super) fn prepared_bytes(&mut self, length: usize) {
        // The old gateway explicitly allowed preparing an admitted body to grow it.
        self.resize(length, false)
            .expect("prepared length is not a new admission");
    }
    fn resize(&mut self, n: usize, enforce: bool) -> Result<(), ApiError> {
        let mut s = self.metrics.state.lock().unwrap();
        let total = s.reserved - self.reserved + n;
        if enforce && self.metrics.limit != 0 && total > self.metrics.limit {
            return Err(ApiError {
                status: 429,
                code: "body_budget".into(),
                message: "Request body budget is full.".into(),
                param: None,
            });
        }
        s.reserved = total;
        s.peak = total.max(s.peak);
        self.reserved = n;
        Ok(())
    }
    pub(super) fn queued(&mut self) {
        self.metrics
            .state
            .lock()
            .unwrap()
            .live
            .get_mut(&self.caller)
            .unwrap()
            .queued += 1;
        self.phase = Phase::Queue;
    }
    pub(super) fn running(&mut self) {
        let mut s = self.metrics.state.lock().unwrap();
        let l = s.live.get_mut(&self.caller).unwrap();
        if self.phase == Phase::Queue {
            l.queued -= 1;
        }
        l.inflight += 1;
        self.phase = Phase::Prepare;
    }
    pub(super) fn upstream(&mut self) {
        self.phase = Phase::Upstream;
    }
    pub(super) fn response_status(&mut self, status: u16) {
        // The Python proxy called an upstream authentication failure or redirect upstream_status.
        self.unexpected_status = matches!(status, 300..=399 | 401 | 403);
    }
    pub(super) fn streaming(&mut self) {
        self.phase = Phase::Stream;
    }
    pub(super) fn finish(
        &self,
        model: &str,
        api: &str,
        status: u16,
        complete: bool,
        local: Option<&str>,
        usage: &Usage,
    ) {
        let c = self.caller.as_str();
        let mut s = self.metrics.state.lock().unwrap();
        if !complete {
            let stage = match self.phase {
                Phase::Body => "body",
                Phase::Queue => "queue",
                Phase::Prepare => "prepare",
                Phase::Upstream => "upstream",
                Phase::Stream => "stream",
            };
            add(&mut s.gone, [c, stage], 1);
        }
        if !matches!(self.phase, Phase::Upstream | Phase::Stream) {
            if let Some(reason) = local {
                add(&mut s.rejected, [c, reason], 1);
            }
            return;
        }
        let result = if !complete {
            if self.phase == Phase::Stream {
                "client_abort"
            } else {
                "client_gone"
            }
        } else if local.is_some() {
            if self.phase == Phase::Stream {
                "upstream_abort"
            } else {
                "upstream_error"
            }
        } else if self.unexpected_status {
            "upstream_status"
        } else {
            match status / 100 {
                2 => "2xx",
                3 => "3xx",
                4 => "4xx",
                5 => "5xx",
                _ => "err",
            }
        };
        let src = if usage.seen() {
            "upstream"
        } else if matches!(result, "client_abort" | "client_gone" | "upstream_abort") {
            result
        } else if status == 200 {
            "missing"
        } else {
            "n/a"
        };
        add(&mut s.requests, [c, model, api, result], 1);
        add(&mut s.sources, [c, api, src], 1);
        for (k, n) in [
            ("prompt", usage.prompt),
            ("cached", usage.cached),
            ("completion", usage.completion),
            ("reasoning", usage.reasoning),
        ] {
            if let Some(n) = n.filter(|n| *n != 0) {
                add(&mut s.tokens, [c, model, api, k], n);
            }
        }
    }
}
impl Drop for Request {
    fn drop(&mut self) {
        let mut s = self.metrics.state.lock().unwrap();
        s.reserved -= self.reserved;
        let l = s.live.get_mut(&self.caller).unwrap();
        l.pending -= 1;
        if self.phase == Phase::Queue {
            l.queued -= 1;
        }
        if self.phase.active() {
            l.inflight -= 1;
        }
    }
}

// Worker errors may carry external strings. Only known local categories become labels.
pub(super) fn reason(error: &ApiError, stage: &str) -> &'static str {
    match error.code.as_str() {
        "request_too_large" => "body_too_large",
        "caller_concurrency_limit" => "concurrency_limit",
        "invalid_value" if stage == "json_parse" => "invalid_json",
        "invalid_value" if stage == "request_read" => "bad_body",
        "upstream_timeout" if stage == "request_read" => "body_timeout",
        "invalid_value" => "invalid_value",
        "body_budget" => "body_budget",
        "model_not_found" => "model_not_found",
        "pending_limit" => "pending_limit",
        "gateway_capacity_exceeded" => "gateway_capacity_exceeded",
        "unsupported_parameter" => "unsupported_parameter",
        "media_too_large" => "media_too_large",
        "history_unavailable" => "history_unavailable",
        "response_not_found" => "response_not_found",
        "upstream_timeout" => "upstream_timeout",
        _ => "other_local_error",
    }
}
