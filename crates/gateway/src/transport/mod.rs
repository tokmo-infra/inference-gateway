use crate::error::invalid;
pub mod bandwidth;
pub mod budget;
mod conversations;
mod deep_tools;
pub mod failure_log;
pub mod failure_reason;
pub mod http_accept;
pub mod ingress;
pub mod ledger;
pub mod listener;
pub mod maintenance_canary;
pub mod metrics;
mod moderation;
mod plain_compat;
pub mod tls;
pub mod tls_callers;
#[cfg(feature = "wan-zstd")]
mod wan_zstd;
use crate::{
    backends,
    config::{Rules, Target},
    error::ApiError,
    history::{self, Cluster, Turn},
    media,
    models::Family,
    protocol::{
        Api, errors, legacy_chat, reasoning_tokens,
        stream::{Projector, project_response},
        tools::{self, ToolStream},
    },
};
use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, Request, State},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use budget::{Budget, Reservation};
use futures_util::StreamExt;
use http::{HeaderValue, StatusCode};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};
type Result<T> = std::result::Result<T, ApiError>;
const DEEPSEEK_BETA_CHAT: &str = "/beta/chat/completions";
pub type SelectedOriginCheck = Box<dyn Fn(&str) -> std::result::Result<(), String> + Send + Sync>;
pub struct App {
    pub moonshot_messages_path: bool,
    pub tls_callers: Option<Arc<tls_callers::Metrics>>,
    pub ledger: Option<Arc<ledger::Ledger>>,
    pub node: String,
    pub callers: Option<arc_swap::ArcSwap<ingress::Registry>>,
    pub failure_log: Option<failure_log::FailureLog>,
    pub failure_log_unavailable: bool,
    pub rules: arc_swap::ArcSwap<Rules>,
    pub selected_origin_check: Option<SelectedOriginCheck>,
    pub client: reqwest::Client,
    pub media: media::Adapter,
    pub history: Option<Arc<Cluster>>,
    pub history_models: std::collections::HashSet<String>,
    pub tenant: String,
    pub reasoning_keys: Option<arc_swap::ArcSwap<reasoning_tokens::Keys>>,
    pub prompt_edge_identity: Option<crate::protocol::prompt_registry::EdgeIdentity>,
    pub key: Vec<u8>,
    pub legacy_cache: Option<backends::LegacyBindingCache>,
    pub body_budget: Arc<Budget>,
    pub stream_budget: Arc<Budget>,
    pub inflight: Inflight,
    pub cpu: Arc<Semaphore>,
    pub metrics: Arc<metrics::Metrics>,
    pub workers: usize,
    pub rules_path: PathBuf,
    pub bandwidth: Option<Arc<bandwidth::Bandwidth>>,
}

pub struct Inflight {
    limit: usize,
    active: Arc<AtomicUsize>,
}

impl Inflight {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            active: Arc::default(),
        }
    }

    fn limit(&self) -> usize {
        self.limit
    }
    fn active(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    // Admission never waits. Zero disables the limit but still counts active streams.
    fn try_admit(&self) -> Option<InflightGuard> {
        self.active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                if self.limit == 0 || n < self.limit {
                    n.checked_add(1)
                } else {
                    None
                }
            })
            .ok()?;
        Some(InflightGuard(self.active.clone()))
    }
}

struct InflightGuard(Arc<AtomicUsize>);
impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

#[test]
fn admission_releases_capacity_after_cancellation() {
    for limit in [0, 4] {
        let pool = Inflight::new(limit);
        std::thread::scope(|scope| {
            let attempts: Vec<_> = (0..16).map(|_| scope.spawn(|| pool.try_admit())).collect();
            let mut held: Vec<_> = attempts
                .into_iter()
                .filter_map(|h| h.join().unwrap())
                .collect();
            assert_eq!(held.len(), if limit == 0 { 16 } else { limit });
            assert_eq!(pool.active(), held.len());
            drop(held.pop());
            assert!(pool.try_admit().is_some());
        });
        assert_eq!(pool.active(), 0);
    }
}

fn timeout() -> ApiError {
    ApiError::new(504, "upstream_timeout", "The upstream service timed out.")
}
fn io_metadata(
    error: &(dyn std::error::Error + 'static),
) -> Option<(std::io::ErrorKind, Option<i32>)> {
    let mut source = Some(error);
    for _ in 0..16 {
        let current = source?;
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            return Some((io.kind(), io.raw_os_error()));
        }
        source = current.source();
    }
    None
}
fn transport(e: reqwest::Error, request_id: &str, stage: &'static str) -> ApiError {
    let io = io_metadata(&e);
    // Log bounded categories only: error Display/Debug can expose URLs,
    // credentials or upstream response text. Public errors remain neutral.
    eprintln!(
        "[shim transport] request_id={} stage={} timeout={} connect={} body={} decode={} io_kind={:?} io_errno={:?}",
        request_id,
        stage,
        e.is_timeout(),
        e.is_connect(),
        e.is_body(),
        e.is_decode(),
        io.map(|v| v.0),
        io.and_then(|v| v.1)
    );
    let timed_out = e.is_timeout();
    let mut result = if timed_out {
        timeout()
    } else {
        ApiError::backend()
    };
    let (code, step) = if stage == "upstream_read" {
        ("upstream_read_failed", "reading the upstream response body")
    } else if e.is_connect() {
        (
            "upstream_connect_failed",
            "establishing the upstream connection",
        )
    } else {
        (
            "upstream_send_failed",
            "sending the request or waiting for upstream response headers",
        )
    };
    if !timed_out {
        result.code = code.into();
    }
    let failure = if timed_out { "timed out" } else { "failed" };
    result.message = format!("The gateway {failure} while {step}.");
    result
}

#[cfg(test)]
mod diagnostic_tests {
    use super::io_metadata;

    #[derive(Debug)]
    struct Wrapped(std::io::Error);
    impl std::fmt::Display for Wrapped {
        fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            panic!("diagnostics must not format arbitrary error messages")
        }
    }
    impl std::error::Error for Wrapped {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn captures_nested_io_kind_and_errno_without_formatting_messages() {
        let error = Wrapped(std::io::Error::from_raw_os_error(libc::ETIMEDOUT));
        assert_eq!(
            io_metadata(&error),
            Some((std::io::ErrorKind::TimedOut, Some(libc::ETIMEDOUT)))
        );
        let error = Wrapped(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "private upstream text",
        ));
        assert_eq!(
            io_metadata(&error),
            Some((std::io::ErrorKind::ConnectionReset, None))
        );
    }
}
fn clean(s: &str) -> String {
    s.chars()
        .take(1000)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
fn header(s: &str) -> HeaderValue {
    HeaderValue::from_str(
        &s.chars()
            .take(1000)
            .map(|c| {
                if c.is_ascii() && !c.is_control() {
                    c
                } else {
                    '?'
                }
            })
            .collect::<String>(),
    )
    .unwrap()
}
// Build the HTTP entity once so the archive and caller see the same bytes.
fn error_response(
    error: ApiError,
    api: Api,
    id: &str,
    record: Option<&mut failure_log::Record>,
) -> Response {
    render_error(&error, api, id, record, false)
}

// Upstream validation errors carry the request ID in the JSON envelope too.
fn render_error(
    error: &ApiError,
    api: Api,
    id: &str,
    record: Option<&mut failure_log::Record>,
    upstream_validation: bool,
) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let messages = matches!(api, Api::Messages | Api::CountTokens);
    let mut envelope = error.envelope(messages);
    if messages
        && (upstream_validation || status == StatusCode::BAD_REQUEST && error.param.is_some())
    {
        envelope["error"]["param"] = json!(error.param);
    }
    if upstream_validation || api == Api::Messages && matches!(error.status, 400 | 422) {
        envelope["error"]["request_id"] = json!(id);
    }
    let data = json_bytes(envelope);
    let mut response =
        (status, [("content-type", "application/json")], data.clone()).into_response();
    response.headers_mut().insert("x-request-id", header(id));
    response
        .headers_mut()
        .insert("x-tokmo-request-id", header(id));
    if messages && (status == StatusCode::BAD_REQUEST || upstream_validation && error.status == 422) {
        response
            .headers_mut()
            .insert("x-tokmo-error-code", header(&error.code));
    }
    if !upstream_validation {
        response
            .headers_mut()
            .insert("server", HeaderValue::from_static("tokmo"));
        if error.status == 429
            || (error.status == 503
                && matches!(
                    error.code.as_str(),
                    "gateway_capacity_exceeded"
                        | "history_unavailable"
                        | "reasoning_index_unavailable"
                        | "media_worker_unavailable"
                        | "media_queue_full"
                        | "media_queue_timeout"
                ))
        {
            response
                .headers_mut()
                .insert("retry-after", HeaderValue::from_static("1"));
        }
    }
    capture_response(record, &response, &data);
    response
}
fn json_bytes(value: Value) -> Bytes {
    Bytes::from(serde_json::to_vec(&value).expect("serializing a JSON value to Vec"))
}
fn capture_response(record: Option<&mut failure_log::Record>, response: &Response, data: &Bytes) {
    if let Some(record) = record {
        record.response_headers(response.headers());
        record.response_body(data);
    }
}
impl App {
    // The primary/standby check enumerates interfaces with getifaddrs. Keep it
    // fresh for each dispatch without blocking the async worker or caching a verdict.
    pub(crate) async fn verify_selected_origin(
        self: &Arc<Self>,
        origin: &str,
    ) -> std::result::Result<(), String> {
        let app = self.clone();
        let origin = origin.to_owned();
        tokio::task::spawn_blocking(move || {
            let verify = app
                .selected_origin_check
                .as_ref()
                .ok_or("missing origin check")?;
            verify(&origin)
        })
        .await
        .map_err(|_| "origin check task failed".to_owned())?
    }

    fn caller_metrics(&self, listener: ingress::Listener) -> Option<&Arc<tls_callers::Metrics>> {
        self.tls_callers
            .as_ref()
            .filter(|_| listener == ingress::Listener::Tls)
    }
}
#[tokio::test(flavor = "current_thread")]
async fn selected_origin_check_runs_off_worker_and_rechecks_locality() {
    let worker = std::thread::current().id();
    let calls = AtomicUsize::new(0);
    let origin = "http://10.0.0.4:8000";
    let app = Arc::new(App {
        selected_origin_check: Some(Box::new(move |selected| {
            assert_ne!(std::thread::current().id(), worker);
            assert_eq!(selected, origin);
            match calls.fetch_add(1, Ordering::Relaxed) {
                0 => Ok(()),
                _ => Err("now local".into()),
            }
        })),
        moonshot_messages_path: false,
        tls_callers: None,
        ledger: None,
        node: String::new(),
        callers: None,
        failure_log: None,
        failure_log_unavailable: false,
        rules: arc_swap::ArcSwap::from_pointee(Rules::default()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        media: media::Adapter::new(false, false, "", false).unwrap(),
        history: None,
        history_models: Default::default(),
        tenant: String::new(),
        reasoning_keys: None,
        prompt_edge_identity: None,
        key: Vec::new(),
        legacy_cache: None,
        body_budget: Budget::new(1024),
        stream_budget: Budget::new(1024),
        inflight: Inflight::new(1),
        cpu: Arc::new(Semaphore::new(1)),
        metrics: Default::default(),
        workers: 1,
        rules_path: Default::default(),
        bandwidth: None,
    });
    app.verify_selected_origin(origin).await.unwrap();
    assert_eq!(app.verify_selected_origin(origin).await.unwrap_err(), "now local");
}
#[derive(Default, serde::Serialize)]
struct FirstTimes {
    upstream_byte: Option<u64>,
    event: Option<u64>,
    reasoning: Option<u64>,
    text: Option<u64>,
    tool: Option<u64>,
}
impl FirstTimes {
    fn observe(&mut self, s: crate::protocol::stream::Signals, ms: u64) {
        if s.event {
            self.event.get_or_insert(ms);
        }
        if s.reasoning {
            self.reasoning.get_or_insert(ms);
        }
        if s.text {
            self.text.get_or_insert(ms);
        }
        if s.tool {
            self.tool.get_or_insert(ms);
        }
    }
}
fn cancellation(complete: bool, headers: bool) -> &'static str {
    if complete {
        "upstream_499"
    } else if headers {
        "client_abort"
    } else {
        "client_gone"
    }
}
fn accounting_labels(
    measured: bool,
    status: u16,
    complete: bool,
    http_status: Option<u16>,
    error: Option<&str>,
) -> (&'static str, Option<&str>) {
    let src = if measured {
        "upstream"
    } else if status == 499 {
        cancellation(complete, http_status.is_some())
    } else if http_status == Some(200) && status != 200 {
        "upstream_abort"
    } else if status == 200 {
        "missing"
    } else {
        "n/a"
    };
    let err = if status == 499 {
        Some(cancellation(complete, http_status.is_some()))
    } else {
        error
    };
    (src, err)
}
#[test]
fn cancellation_is_orthogonal_to_measured_usage() {
    assert_eq!(
        accounting_labels(true, 499, false, Some(200), None),
        ("upstream", Some("client_abort"))
    );
    assert_eq!(
        accounting_labels(false, 499, false, None, None),
        ("client_gone", Some("client_gone"))
    );
    assert_eq!(
        accounting_labels(true, 499, true, Some(499), None),
        ("upstream", Some("upstream_499"))
    );
    assert_eq!(
        accounting_labels(true, 502, true, Some(502), Some("invalid_tool")),
        ("upstream", Some("invalid_tool"))
    );
}
struct Observation {
    first_ms: FirstTimes,
    tls_request: Option<tls_callers::Request>,
    tls_error: Option<&'static str>,
    diagnostic: failure_reason::Context,
    start: Instant,
    stats: Arc<metrics::Metrics>,
    id: String,
    model: String,
    path: String,
    upstream: String,
    ua: String,
    source: String,
    xff: String,
    stream: bool,
    stream_input: &'static str,
    max_tokens: String,
    inbytes: usize,
    status: u16,
    complete: bool,
    // The observation moves into the SSE body and is dropped on EOF or cancellation.
    _inflight: InflightGuard,
    caller: Option<ingress::VerifiedCaller>,
    _pending: Option<OwnedSemaphorePermit>,
    caller_permit: Option<OwnedSemaphorePermit>,
    usage: ledger::Usage,
    outbytes: usize,
    ledger: Option<Arc<ledger::Ledger>>,
    node: String,
    wall_start: f64,
    api: Api,
    error_code: Option<String>,
    http_status: Option<u16>,
    failure: Option<(Arc<App>, failure_log::Record)>,
}
impl Observation {
    fn stage(&mut self, stage: &str) {
        if let Some((_, record)) = &mut self.failure {
            record.stage(stage);
        }
    }
    fn failure_error(&mut self, error: &ApiError) {
        self.tls_error = Some(tls_callers::reason(error, self.diagnostic.stage));
        self.error_code = Some(error.code.clone());
        if let Some((_, record)) = &mut self.failure {
            record.error(error);
        }
    }
}
impl Drop for Observation {
    fn drop(&mut self) {
        let status = if !self.complete { 499 } else { self.status };
        if status != 200 {
            self.diagnostic.emit(
                &self.id,
                &self.path,
                &self.model,
                status,
                self.start.elapsed().as_millis(),
            );
        }
        let api = match self.api {
            Api::Chat => "chat",
            Api::Responses => "responses",
            Api::Messages => "messages",
            Api::CountTokens => "count_tokens",
        };
        if let Some(tx) = &self.tls_request {
            tx.finish(
                &self.model,
                api,
                status,
                self.complete,
                self.tls_error,
                &self.usage,
            );
        }
        if let (Some(ledger), Some(caller)) = (&self.ledger, &self.caller) {
            let (src, err) = accounting_labels(
                self.usage.seen(),
                status,
                self.complete,
                self.http_status,
                self.error_code.as_deref(),
            );
            ledger.submit(json!({"v": 1, "ts":self.wall_start, "end":ledger::timestamp(), "node":self.node,
                "first_ms":self.first_ms,"http_status":self.http_status,"rid": self.id,"caller":caller.name(),"auth":caller.auth,"listener":caller.listener.label(),"api":api,
                "model":self.model,"upstream":failure_log::safe_route(&self.upstream),"stream":self.stream,"stream_input":self.stream_input,"status":status,"err":err,
                "prompt":self.usage.prompt.unwrap_or(0),"cached":self.usage.cached.unwrap_or(0),"cached_measured":self.usage.cached,"completion":self.usage.completion.unwrap_or(0),
                "reasoning":self.usage.reasoning.unwrap_or(0),"usage_src":src,"up_id":self.usage.up_id,"inbytes":self.inbytes,"outbytes":self.outbytes}));
        }
        if status != 200
            && let Some((app, mut record)) = self.failure.take()
        {
            record.put("model", json!(self.model));
            record.put("upstream", json!(failure_log::safe_route(&self.upstream)));
            record.put(
                "duration_ms",
                json!(self.start.elapsed().as_millis() as u64),
            );
            record.put("complete", json!(self.complete));
            app.failure_log
                .as_ref()
                .unwrap()
                .submit(record, status, self.http_status);
        }
        if !self.complete {
            self.stats.cancelled.fetch_add(1, Ordering::Relaxed);
        } else {
            self.stats.done.fetch_add(1, Ordering::Relaxed);
            if status >= 400 {
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.stats.observe(6, self.start.elapsed());
        eprintln!(
            "[shim {}] POST {} model={} -> {} ua={} status={} dur={:.1}s rw=rust-core src={} xff={} stream={} max_tokens={} request_id={} inbytes={} stream_input={}",
            chrono::Utc::now().format("%F %T"),
            clean(&self.path),
            clean(&self.model),
            self.upstream,
            clean(&self.ua),
            status,
            self.start.elapsed().as_secs_f64(),
            self.source,
            clean(&self.xff),
            u8::from(self.stream),
            clean(&self.max_tokens),
            self.id,
            self.inbytes,
            self.stream_input
        );
    }
}
pub fn router(app: Arc<App>) -> Router {
    let router = public_router(app.clone(), ingress::Listener::Plain);
    if app.callers.is_some() {
        router
    } else {
        router.merge(management_router(app))
    }
}
pub fn with_owner_probe(router: Router) -> Router {
    router.route("/shim_health", get(owner_probe))
}
async fn owner_probe(ConnectInfo(listener::Peer(peer)): ConnectInfo<listener::Peer>) -> Response {
    if peer.ip().is_loopback() {
        Json(json!({"ok": true})).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}
pub fn management_router(app: Arc<App>) -> Router {
    Router::new()
        .route("/shim_health", get(health))
        .route("/metrics", get(metrics))
        .route("/shim_metrics", get(metrics))
        .with_state(app)
}
pub fn public_router(app: Arc<App>, listener: ingress::Listener) -> Router {
    failure_reason::initialize();
    let mut router = if listener == ingress::Listener::Tls {
        // any() suppresses Axum's automatic Allow, which can disclose a path
        // before the caller ACL. Register HEAD explicitly to avoid GET fallback.
        let models = any(tls_route_rejection)
            .get(models)
            .head(tls_route_rejection);
        let post = any(tls_route_rejection).post(handle);
        let hidden = any(tls_hidden).post(handle);
        Router::new()
            .route(
                "/shim_health",
                any(tls_route_rejection)
                    .get(tls_health)
                    .head(tls_route_rejection),
            )
            .route("/v1/models", models)
            .route("/v1/chat/completions", post.clone())
            .route(DEEPSEEK_BETA_CHAT, post.clone())
            .route("/v1/responses", post)
            .route("/v1/messages", hidden.clone())
            .route("/v1/messages/count_tokens", hidden)
            .fallback(tls_route_rejection)
    } else {
        Router::new()
            .route("/v1/models", get(models))
            .route("/v1/chat/completions", post(handle))
            .route(DEEPSEEK_BETA_CHAT, post(handle))
            .route("/v1/responses", post(handle))
            .route("/v1/messages", post(handle))
            .route("/v1/messages/count_tokens", post(handle))
            .fallback(unmatched)
            .method_not_allowed_fallback(wrong_method)
    };
    if app.moonshot_messages_path {
        let messages = if listener == ingress::Listener::Tls {
            any(tls_hidden).post(moonshot_messages)
        } else {
            post(moonshot_messages)
        };
        router = router.route("/anthropic/v1/messages", messages);
    }
    if listener == ingress::Listener::Tls && app.callers.is_some() {
        router = router.merge(conversations::routes());
    }
    router.layer(Extension(listener)).with_state(app)
}

// New API's Moonshot adapter preserves native Messages but prefixes its path.
// Resolve only that exact alias; reuse the canonical endpoint's authentication,
// caller/path/model ACLs, policy, streaming and accounting unchanged.
async fn moonshot_messages(
    app: State<Arc<App>>,
    peer: ConnectInfo<listener::Peer>,
    listener: Extension<ingress::Listener>,
    mut request: Request,
) -> Response {
    let mut parts = request.uri().clone().into_parts();
    let path = match request.uri().query() {
        Some(query) => format!("/v1/messages?{query}"),
        None => "/v1/messages".to_owned(),
    };
    parts.path_and_query = Some(path.parse().expect("valid canonical Messages path"));
    *request.uri_mut() = http::Uri::from_parts(parts).expect("valid canonical Messages URI");
    handle(app, peer, listener, request).await
}
#[derive(Clone)]
pub struct TlsReadiness(pub Arc<dyn Fn() -> bool + Send + Sync>);

async fn tls_health(
    State(app): State<Arc<App>>,
    peer: ConnectInfo<listener::Peer>,
    request: Request,
) -> Response {
    if request.uri().authority().is_some() && request.version() != http::Version::HTTP_2 {
        return tls_route_rejection(State(app), peer, request).await;
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let ok = request
        .extensions()
        .get::<TlsReadiness>()
        .is_none_or(|readiness| (readiness.0)());
    (
        if ok {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        [("x-request-id", id.clone()), ("x-tokmo-request-id", id)],
        Json(json!({"ok":ok})),
    )
        .into_response()
}
async fn tls_hidden(
    State(app): State<Arc<App>>,
    ConnectInfo(listener::Peer(source)): ConnectInfo<listener::Peer>,
    request: Request,
) -> Response {
    // Preserve the opaque 404. Attribute an authenticated method denial only internally.
    if let Some(m) = &app.tls_callers
        && let Ok(Some(c)) = authorized(&app, &request, source, ingress::Listener::Tls)
    {
        m.reject(c.name(), "method_not_allowed");
    }
    unmatched(State(app), request).await
}
async fn tls_route_rejection(
    State(app): State<Arc<App>>,
    ConnectInfo(listener::Peer(source)): ConnectInfo<listener::Peer>,
    request: Request,
) -> Response {
    let path = routing_label(&request);
    let (error, allow) = match authorized(&app, &request, source, ingress::Listener::Tls) {
        Err(e) => (e, None),
        Ok(Some(c)) => {
            if let Some(m) = &app.tls_callers {
                m.reject(c.name(), "method_not_allowed");
            }
            // authorized() only admits exact business paths. The two Messages
            // routes have their own hidden fallback and never reach this arm.
            let method = if path == "/v1/models" { "GET" } else { "POST" };
            (
                ApiError::new(405, "method_not_allowed", "Method is not allowed."),
                Some(method),
            )
        }
        Ok(None) => (
            ApiError::new(
                503,
                "caller_config_unavailable",
                "Caller configuration is unavailable.",
            ),
            None,
        ),
    };
    let id = uuid::Uuid::new_v4().simple().to_string();
    let status = error.status;
    let mut record = rejected(&app, &request, &id, path, "routing", &error);
    let mut response = error_response(error, Api::Chat, &id, record.as_mut());
    if let Some(method) = allow {
        response
            .headers_mut()
            .insert(http::header::ALLOW, HeaderValue::from_static(method));
        if let Some(record) = &mut record {
            record.response_headers(response.headers());
        }
    }
    submit_rejection(&app, record, status);
    response
}
// Routing rejections have no accepted request body. Keep the wire response
// unchanged and never persist arbitrary URI text, which may contain secrets.
async fn unmatched(State(app): State<Arc<App>>, request: Request) -> Response {
    routing_rejection(&app, request, StatusCode::NOT_FOUND, "path_not_found")
}
async fn wrong_method(State(app): State<Arc<App>>, request: Request) -> Response {
    routing_rejection(
        &app,
        request,
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
    )
}
fn routing_label(request: &Request) -> &str {
    match request.uri().path() {
        path @ ("/v1/models"
        | "/v1/chat/completions"
        | DEEPSEEK_BETA_CHAT
        | "/v1/responses"
        | "/v1/messages"
        | "/v1/messages/count_tokens"
        | "/shim_health") => path,
        _ => "(unmatched)",
    }
}
fn routing_rejection(
    app: &App,
    request: Request,
    status: StatusCode,
    code: &'static str,
) -> Response {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let path = routing_label(&request);
    let error = ApiError::new(
        status.as_u16(),
        code,
        status.canonical_reason().unwrap_or("Request rejected"),
    );
    let mut response = status.into_response();
    response.headers_mut().insert("x-request-id", header(&id));
    response
        .headers_mut()
        .insert("x-tokmo-request-id", header(&id));
    let mut failure = rejected(app, &request, &id, path, "routing", &error);
    capture_response(failure.as_mut(), &response, &Bytes::new());
    submit_rejection(app, failure, status.as_u16());
    response
}
fn rejected(
    app: &App,
    request: &Request,
    id: &str,
    path: &str,
    stage: &'static str,
    error: &ApiError,
) -> Option<failure_log::Record> {
    let mut diagnostic = failure_reason::Context::new(request.headers());
    diagnostic.stage = stage;
    diagnostic.http_status = Some(error.status);
    diagnostic.local(error);
    diagnostic.emit(id, path, "-", error.status, 0);
    app.failure_log.as_ref().map(|log| {
        let mut record = log.record(id, path, "-", request);
        record.stage(stage);
        record.error(error);
        record
    })
}
fn submit_rejection(app: &App, record: Option<failure_log::Record>, status: u16) {
    if let (Some(log), Some(record)) = (&app.failure_log, record) {
        log.submit(record, status, Some(status));
    }
}
fn authorized(
    app: &App,
    request: &Request,
    source: std::net::SocketAddr,
    listener: ingress::Listener,
) -> Result<Option<ingress::VerifiedCaller>> {
    let Some(registry) = &app.callers else {
        return Ok(None);
    };
    let registry = registry.load();
    let mut identified = None;
    let caller = registry
        .authenticate_identified(request.headers(), source.ip(), listener, &mut identified)
        .inspect_err(|e| {
            if let Some(m) = app.caller_metrics(listener) {
                m.reject(identified.unwrap_or("-"), &e.code);
            }
        })?;
    if !caller.path_allowed(request.uri().path())
        || request.uri().authority().is_some() && request.version() != http::Version::HTTP_2
    {
        if let Some(m) = app.caller_metrics(listener) {
            m.reject(caller.name(), "path_not_allowed");
        }
        return Err(ApiError::path_not_allowed());
    }
    Ok(Some(caller))
}
async fn health(State(app): State<Arc<App>>) -> Json<Value> {
    let rules = app.rules.load();
    let policies: std::collections::BTreeMap<_, _> = rules
        .backend_bindings
        .iter()
        .map(|(name, b)| {
            (
                name,
                json!({
                    "parameter_policy":b.parameter_policy,
                    "profile":b.profile,
                    "model_family":b.model_family,
                    "default_temperature":b.default_temperature,
                    "default_thinking_off":b.default_thinking_off,
                    "deepseek_stateless_compat":b.deepseek_stateless_compat,
                    "sampling_canary":b.sampling_canary.is_some(),
                }),
            )
        })
        .collect();
    Json(
        json!({"ok":true,"runtime":"rust","pid":std::process::id(),"workers":app.workers,"model_routes":rules.model_routes,"model_policies":policies,"hot_backend_generation":rules.hot_backend_origins.as_ref().map(|h| h.generation),"max_inflight":app.inflight.limit(),"inflight":app.inflight.active(),"request_memory_bytes":app.body_budget.used(),"stream_memory_bytes":app.stream_budget.used()}),
    )
}
async fn metrics(State(app): State<Arc<App>>) -> String {
    let mut text = format!(
        "{}shim_inflight {}\nshim_request_memory_bytes {}\nshim_stream_memory_bytes {}\n",
        app.metrics.render(),
        app.inflight.active(),
        app.body_budget.used(),
        app.stream_budget.used()
    );
    if let Some(b) = &app.bandwidth {
        text.push_str(&format!("shim_media_budget_payload_bytes_per_second {}\nshim_media_budget_charged_bytes_total {}\nshim_media_budget_wait_seconds_total {}\n",b.payload_bytes_per_second(),b.charged_bytes.load(Ordering::Relaxed),b.wait_us.load(Ordering::Relaxed)as f64/1e6));
    }
    #[cfg(feature = "wan-zstd")]
    text.push_str(&wan_zstd::metrics());
    text.push_str(&failure_reason::metrics());
    text.push_str(&shared_diagnostics::metrics());
    if let Some(ledger) = &app.ledger {
        text.push_str(&ledger.metrics());
    }
    text.push_str(&format!(
        "shim_failure_log_unavailable {}\n",
        u8::from(app.failure_log_unavailable)
    ));
    if let Some(log) = &app.failure_log {
        text.push_str(&log.metrics());
    }
    text
}
async fn models(
    State(app): State<Arc<App>>,
    ConnectInfo(listener::Peer(source)): ConnectInfo<listener::Peer>,
    Extension(listener): Extension<ingress::Listener>,
    request: Request,
) -> Response {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let caller = match authorized(&app, &request, source, listener) {
        Ok(c) => c,
        Err(e) => {
            let status = e.status;
            let mut record = rejected(&app, &request, &id, "/v1/models", "authentication", &e);
            let response = error_response(e, Api::Chat, &id, record.as_mut());
            submit_rejection(&app, record, status);
            return response;
        }
    };
    if let (Some(m), Some(c)) = (app.caller_metrics(listener), &caller) {
        m.models(c.name());
    }
    let rules = app.rules.load();
    let mut names: Vec<_> = if caller.is_some() {
        rules
            .canonical_models
            .iter()
            .filter(|m| rules.backend_bindings.contains_key(&rules.resolve(m)))
            .cloned()
            .collect()
    } else {
        vec![]
    };
    if caller.is_none() || rules.canonical_models.is_empty() {
        names.extend(rules.backend_bindings.keys().cloned());
        if caller.is_none() {
            names.extend(rules.model_alias.keys().cloned());
        }
    }
    names.extend(rules.model_forwarding.keys().cloned());
    names.sort();
    names.dedup();
    names.retain(|m| {
        caller.as_ref().is_none_or(|c| match rules.forwarding(m) {
            Some((public, _)) => c.model_allowed(public),
            None => c.model_allowed(&rules.resolve(m)),
        })
    });
    let mut response = Json(
        json!({"object":"list","data":names.into_iter().map(|id|json!({"id":id,"object":"model","created":0,"owned_by":"tokmo"})).collect::<Vec<_>>()}),
    ).into_response();
    response
        .headers_mut()
        .insert("x-tokmo-request-id", header(&id));
    response
}
async fn handle(
    State(app): State<Arc<App>>,
    ConnectInfo(listener::Peer(source)): ConnectInfo<listener::Peer>,
    Extension(listener): Extension<ingress::Listener>,
    request: Request,
) -> Response {
    let start = Instant::now();
    let api = if request.uri().path() == DEEPSEEK_BETA_CHAT {
        Api::Chat
    } else {
        Api::from_endpoint(request.uri().path()).unwrap()
    };
    let authorization = authorized(&app, &request, source, listener).and_then(|caller| {
        if let Some(canary) = request.extensions().get::<maintenance_canary::Canary>()
            && !canary.allowed_caller(caller.as_ref())
        {
            return Err(ApiError::model_not_found());
        }
        Ok(caller)
    });
    if listener == ingress::Listener::Tls
        && matches!(api, Api::Messages | Api::CountTokens)
        && !matches!(authorization, Ok(Some(_)))
    {
        return unmatched(State(app), request).await;
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let mut diagnostic = failure_reason::Context::new(request.headers());
    let mut failure = app.failure_log.as_ref().map(|log| {
        log.record(
            &id,
            request.uri().path(),
            &source.ip().to_string(),
            &request,
        )
    });
    let reject = |error: ApiError,
                  stage,
                  mut record: Option<failure_log::Record>,
                  mut context: failure_reason::Context| {
        if let Some(record) = &mut record {
            record.stage(stage);
            record.error(&error);
        }
        let status = error.status;
        let response = error_response(error.clone(), api, &id, record.as_mut());
        submit_rejection(&app, record, status);
        context.http_status = Some(status);
        context.local(&error);
        context.emit(
            &id,
            request.uri().path(),
            "-",
            status,
            start.elapsed().as_millis(),
        );
        response
    };
    let caller = match authorization {
        Ok(caller) => caller,
        Err(error) => {
            diagnostic.stage = "authentication";
            return reject(error, "authentication", failure, diagnostic);
        }
    };
    let monitor = app.caller_metrics(listener);
    let pending = match caller
        .as_ref()
        .map(|c| {
            if monitor
                .is_some_and(|m| content_length(request.headers()).is_some_and(|n| m.too_large(n)))
            {
                return Err(body_too_large());
            }
            c.pending()
        })
        .transpose()
    {
        Ok(p) => p.flatten(),
        Err(error) => {
            if let (Some(m), Some(c)) = (monitor, &caller) {
                m.reject(c.name(), tls_callers::reason(&error, "admission"));
            }
            return reject(error, "admission", failure, diagnostic);
        }
    };
    if let (Some(caller), Some(record)) = (&caller, &mut failure) {
        record.put("caller", json!(caller.name()));
        record.put("listener", json!(listener.label()));
    }
    let inflight = match app.inflight.try_admit() {
        Some(guard) => guard,
        None => {
            app.metrics.rejected.fetch_add(1, Ordering::Relaxed);
            let error = budget::overloaded();
            if let (Some(m), Some(c)) = (monitor, &caller) {
                m.reject(c.name(), "gateway_capacity_exceeded");
            }
            return reject(error, "admission", failure, diagnostic);
        }
    };
    app.metrics.started.fetch_add(1, Ordering::Relaxed);
    let observation = Observation {
        first_ms: Default::default(),
        tls_request: monitor.zip(caller.as_ref()).map(|(m, c)| m.admit(c.name())),
        tls_error: None,
        diagnostic,
        start,
        stats: app.metrics.clone(),
        id: id.clone(),
        model: "-".into(),
        path: request.uri().path().into(),
        upstream: "-".into(),
        ua: request
            .headers()
            .get("user-agent")
            .and_then(|s| s.to_str().ok())
            .unwrap_or("-")
            .split_whitespace()
            .next()
            .unwrap_or("-")
            .into(),
        source: source.ip().to_string(),
        xff: request
            .headers()
            .get("x-forwarded-for")
            .and_then(|s| s.to_str().ok())
            .unwrap_or("-")
            .into(),
        stream: false,
        stream_input: "unavailable",
        max_tokens: "-".into(),
        inbytes: 0,
        status: 502,
        complete: false,
        _inflight: inflight,
        caller,
        _pending: pending,
        caller_permit: None,
        usage: ledger::Usage::default(),
        outbytes: 0,
        ledger: app.ledger.clone(),
        node: app.node.clone(),
        wall_start: ledger::timestamp(),
        api,
        error_code: None,
        http_status: None,
        failure: failure.map(|record| (app.clone(), record)),
    };
    process(app, request, api, observation).await
}
async fn wait<F, T>(deadline: Option<Instant>, future: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    if let Some(deadline) = deadline {
        tokio::time::timeout_at(deadline, future)
            .await
            .map_err(|_| timeout())?
    } else {
        future.await
    }
}
async fn cpu<F, T>(app: &App, work: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let start = Instant::now();
    let permit = app
        .cpu
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::backend())?;
    app.metrics.observe(1, start.elapsed());
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| ApiError::backend())?
}
fn body_too_large() -> ApiError {
    ApiError::new(413, "request_too_large", "Request body is too large.")
}
fn content_length(headers: &http::HeaderMap) -> Option<u64> {
    headers.get("content-length")?.to_str().ok()?.parse().ok()
}
async fn read_request(
    body: Body,
    reservation: &mut Reservation,
    cap: usize,
    bytes: &mut Vec<u8>,
    mut tx: Option<&mut tls_callers::Request>,
) -> Result<()> {
    let mut stream = body.into_data_stream();
    while let Some(part) = stream.next().await {
        let part = part.map_err(|_| ApiError::invalid("", "Invalid request body."))?;
        let len = bytes.len() + part.len();
        if len > cap {
            return Err(body_too_large());
        }
        if let Some(tx) = tx.as_deref_mut() {
            tx.read_bytes(len)?;
        }
        reservation
            .resize_wait(len.saturating_mul(8) + 65536)
            .await?;
        bytes.extend_from_slice(&part);
    }
    Ok(())
}
async fn process(app: Arc<App>, request: Request, api: Api, mut obs: Observation) -> Response {
    let result = process_inner(app, request, api, &mut obs).await;
    match result {
        Ok((response, Some(stream_state))) => {
            obs.diagnostic.http_status = Some(response.status().as_u16());
            stream_response(response, stream_state, obs)
        }
        Ok((response, None)) => {
            obs.status = response.status().as_u16();
            obs.http_status = Some(obs.status);
            obs.diagnostic.http_status = Some(obs.status);
            obs.complete = true;
            response
        }
        Err(mut error) => {
            if error.code == "upstream_timeout" {
                match obs.diagnostic.stage {
                    "upstream_send" => error.message =
                        "The request timed out before the model service returned response headers."
                            .into(),
                    "upstream_read" => {
                        error.message =
                            "The request timed out while reading the model response.".into()
                    }
                    _ => {}
                }
            }
            obs.failure_error(&error);
            obs.status = error.status;
            obs.http_status = Some(error.status);
            obs.diagnostic.http_status = obs.http_status;
            if obs.diagnostic.reason.is_none() {
                obs.diagnostic.local(&error);
            }
            obs.complete = true;
            error_response(error, api, &obs.id, obs.failure.as_mut().map(|(_, r)| r))
        }
    }
}
struct StreamState {
    upstream: reqwest::Response,
    projector: Projector,
    tools: Option<ToolStream>,
    reservation: Reservation,
    deadline: Option<Instant>,
    idle: Option<Duration>,
}
fn force_usage(body: &mut Value, api: Api, caller: &ingress::VerifiedCaller) {
    if api == Api::Chat && body["stream"] == true && caller.include_usage() {
        if !body["stream_options"].is_object() {
            body["stream_options"] = json!({});
        }
        body["stream_options"]["include_usage"] = json!(true);
    }
}

async fn process_inner(
    app: Arc<App>,
    request: Request,
    api: Api,
    obs: &mut Observation,
) -> Result<(Response, Option<StreamState>)> {
    let rules = app.rules.load_full();
    let ParsedRequest {
        parts,
        mut body,
        mut reservation,
    } = parse_request(&app, request, &rules, obs).await?;
    let caller = obs.caller.clone();
    let canary = parts.extensions.get::<maintenance_canary::Canary>();
    let client_fields = errors::ClientFields::capture(&body);
    if let Some(canary) = canary {
        canary.check(&mut body, &parts.uri)?;
    }
    let managed_conversation = api == Api::Responses && !body["conversation"].is_null();
    let conversation_retry = if managed_conversation {
        let authorized = caller.as_ref().is_some_and(|c| {
            c.listener == ingress::Listener::Tls
                && c.auth == "key"
                && !c.ephemeral()
                && !c.legacy_binding_cache()
                && c.history_channel().is_none()
                && c.path_allowed(conversations::COLLECTION_PATH)
        });
        if !authorized {
            return Err(history::missing());
        }
        if parts.uri.query().is_some() {
            return invalid("conversation", "Query parameters are not supported.");
        }
        conversations::validate_turn(&mut body, obs.inbytes)?;
        history::conversation_retry::tokmo_key(&parts.headers, true)?
    } else {
        None
    };
    let anonymous = caller
        .as_ref()
        .is_some_and(ingress::VerifiedCaller::ephemeral);

    let requested = body["model"]
        .as_str()
        .ok_or_else(|| ApiError::invalid("model", "Expected a model name."))?;
    let forward = rules.forwarding(requested);
    let model = forward.map_or_else(
        || rules.resolve(requested),
        |(_, entry)| entry.upstream_model.clone(),
    );
    let grant = forward.map_or(model.as_str(), |(public, _)| public);
    obs.model = model.clone();
    if caller.as_ref().is_some_and(|c| !c.model_allowed(grant)) {
        return Err(ApiError::model_not_found().at("model"));
    }
    let binding = rules
        .backend_bindings
        .get(&model)
        .ok_or_else(|| ApiError::model_not_found().at("model"))?;
    if !binding.endpoints.iter().any(|e| e == api.endpoint()) {
        return Err(ApiError::new(
            404,
            "invalid_value",
            "This endpoint is not enabled for this model.",
        ));
    }
    if managed_conversation && binding.history_owner(&model) != "shim" {
        return Err(history::unavailable());
    }
    // Authenticate and authorize the method/path, model and binding first. A
    // query is an upstream protocol option, never an input to route selection.
    let path = if anonymous {
        plain_compat::inference_target(&parts.uri)?
    } else if caller.is_some() {
        parts.uri.path()
    } else {
        parts
            .uri
            .path_and_query()
            .map_or(parts.uri.path(), |v| v.as_str())
    };
    let family = binding.family(&model);
    let beta_chat = parts.uri.path() == DEEPSEEK_BETA_CHAT;
    if beta_chat && (family != Family::DeepSeek || binding.target != Target::Dynamo) {
        return Err(ApiError::new(
            404,
            "invalid_value",
            "The beta Chat endpoint is unavailable for this model.",
        ));
    }
    let mut inline_labels = Vec::new();
    let adapt_tools = api == Api::Responses && binding.responses_tools_compat.unwrap_or(true);
    let additional_tools = if adapt_tools {
        tools::lift_additional(&mut body)?
    } else {
        tools::AdditionalTools::default()
    };
    if api == Api::Responses
        && (binding.deepseek_stateless_compat || binding.parameter_policy.inline_enabled())
    {
        crate::models::deepseek_stateless::responses(
            &mut body,
            rules.responses_prompt_registry.is_empty(),
            &binding.parameter_policy,
            binding.deepseek_stateless_compat,
            &mut inline_labels,
        )?;
    }
    let echo_controls = binding.protocol_compat()
        && binding
            .responses_echo_controls
            .unwrap_or(binding.target == Target::Dynamo);
    let mut response_echo = (api == Api::Responses && echo_controls)
        .then(|| crate::protocol::responses::ResponseEcho::capture(&body));
    let wg_channel = caller
        .as_ref()
        .and_then(|c| c.history_channel())
        .filter(|_| {
            api == Api::Responses && binding.contract(&model).wg_history(binding.target)
        });
    let anonymous_response = anonymous && api == Api::Responses && wg_channel.is_none();
    if wg_channel.is_some() && binding.history_owner(&model) != "shim" {
        // A reviewed channel must never silently lose a requested or default store.
        return Err(
            if body
                .get("previous_response_id")
                .is_some_and(|v| !v.is_null())
            {
                history::missing()
            } else {
                history::unavailable()
            },
        );
    }
    let legacy_cache = caller
        .as_ref()
        .is_some_and(ingress::VerifiedCaller::legacy_binding_cache)
        && binding.contract(&model).prefix_cache(binding.target);
    let chat_store_noop = anonymous
        && api == Api::Chat
        && plain_compat::normalize_chat_store(&mut body, &model, binding);
    if legacy_cache || wg_channel.is_some() || chat_store_noop {
        plain_compat::cache_only_input(&mut body, api)?;
    }
    if wg_channel.is_some() {
        plain_compat::responses_input(&mut body, true)?;
    } else if anonymous_response {
        plain_compat::stateless_input(&mut body)?;
    } else if anonymous && api == Api::Chat && body.get("store").is_some_and(|v| v != false) {
        // Chat backends need not support store. Validate it only when supplied.
        return invalid("store", "Anonymous Chat requests cannot request storage.");
    }
    obs.diagnostic
        .received(&body, api, binding.target == Target::Router);
    let ds41_responses =
        api == Api::Responses && backends::prepare::ds41_dynamo_options(&model, binding);
    let public_tls = caller
        .as_ref()
        .is_some_and(|c| c.listener == ingress::Listener::Tls);
    let route = RequestRoute {
        app: &app,
        model: &model,
        binding,
        caller: caller.as_ref(),
        parts: &parts,
        api,
        managed_conversation,
        anonymous_response,
        wg_channel,
        public_tls,
        family,
        grant,
    };
    let private = stages::PrivateResponses::validate(
        route,
        &rules,
        ds41_responses,
        &mut body,
        &mut reservation,
    )?;
    let stored_prompt = private.stored_prompt;
    if family == Family::Kimi
        && obs.inbytes > crate::models::kimi::MAX_BODY_BYTES
        && binding
            .media_inputs
            .get(api.endpoint())
            .and_then(|p| p.limits)
            .is_none()
    {
        return Err(ApiError::new(
            413,
            "request_too_large",
            "Request body exceeds the 150 MB limit.",
        ));
    }
    let tenant = caller.as_ref().map(|c| c.tenant(&app.tenant, &app.key));
    let tenant = tenant.as_deref().unwrap_or(&app.tenant);
    if let Some(c) = &caller {
        if obs.inbytes > c.non_media_body_limit()
            && (family != Family::DeepSeek
                || !media::inline_for(binding.contract(&model), &body, api, ds41_responses))
        {
            return Err(body_too_large());
        }
        obs.stage("caller_admission");
        obs.caller_permit = c
            .run(|| {
                if let Some(tx) = &mut obs.tls_request {
                    tx.queued();
                }
            })
            .await?;
        if let Some(tx) = &mut obs.tls_request {
            tx.running();
        }
        force_usage(&mut body, api, c);
    }
    let deadlines = Deadlines::new(binding, family, managed_conversation, obs.stream, obs.start);
    let preparation_deadline = deadlines.prepare;
    let mut scope = backends::BindingScope::new(tenant, &app.key);
    if caller.is_some() && !anonymous {
        scope.deployment_cache_tenant = Some(&app.tenant);
    }
    if legacy_cache {
        scope.legacy_cache = Some(app.legacy_cache.as_ref().ok_or_else(ApiError::backend)?);
    }
    let low_temperature = binding.sampling_canary.as_ref().is_some_and(|policy| {
        let plain_deployment = caller
            .as_ref()
            .filter(|c| c.ephemeral())
            .map(|_| app.tenant.as_str());
        policy.select(
            &body,
            obs.inbytes,
            api,
            &parts.headers,
            scope,
            binding,
            plain_deployment,
        )
    });
    let mut bound = backends::bind_scoped(binding, &model, scope, &obs.id, &parts.headers)?;
    if anonymous
        && !legacy_cache
        && binding.target == Target::Dynamo
        && binding.session_affinity_header.is_some()
    {
        // A configured session route gets one request's lifetime, even if the
        // caller sent no session header. Never use the source as a session ID.
        let session = backends::opaque_id(
            &app.key,
            "plain-request-session/v1",
            &[tenant, &binding.namespace],
        );
        bound
            .headers
            .insert("x-dynamo-session-id", header(&session));
        bound.session = Some(session);
    }
    if public_tls || anonymous {
        // Unverified source clients also get only these known protocol headers.
        // bind has already rebuilt upstream auth and the scoped identity headers.
        bound.headers.retain(|name, _| {
            matches!(
                name.as_str(),
                "accept"
                    | "user-agent"
                    | "accept-encoding"
                    | "authorization"
                    | "x-request-id"
                    | "x-tenant-id"
                    | "x-dynamo-session-id"
            ) || matches!(api, Api::Messages | Api::CountTokens)
                && matches!(name.as_str(), "anthropic-version" | "anthropic-beta")
        });
    }
    obs.diagnostic.stage = "request_prepare";
    let reasoning_session = private.session(route, &bound.scope, &body)?;
    let check = if api == Api::Chat {
        moderation::take(rules.moderation_routes.get(grant), &mut body)?
    } else {
        None
    };
    let prepared = wait(preparation_deadline, async {
        let optional_hosted_text = ds41_responses
            && binding.responses_optional_hosted_text
            && !managed_conversation
            && !stored_prompt
            && tools::optional_hosted::apply(&mut body);
        let beta_prefix = beta_chat && crate::models::deepseek::prepare_beta_prefix(&mut body)?;
        let legacy_functions = api == Api::Chat
            && binding.target == Target::Dynamo
            && binding.protocol_compat()
            && legacy_chat::prepare_request(&mut body)?;
        // Media type is known only after JSON parsing. Charge its received payload
        // before processing, then pace its outgoing body; never throttle text-only input.
        // Aggregate request memory admission bounds uploads waiting for this budget.
        let detect = |v:&Value| app.bandwidth.is_some() && media::has_payload(binding.contract(&model),v,api,ds41_responses);
        let mut has_media=detect(&body);
        if has_media && let Some(bandwidth) = &app.bandwidth {
                bandwidth.take(obs.inbytes).await;
            }
        let turn = route
            .prepare_history(&mut body, &mut bound, conversation_retry)
            .await?;
        // Shim-owned history has already been authorized and expanded. A shared prefix
        // never authorizes a native backend to resolve stored items, prompts or async jobs.
        if legacy_cache && public_tls && api == Api::Responses {
            plain_compat::reject_backend_references(&body["input"])?;
            for field in ["prompt", "background"] {
                if body
                    .get(field)
                    .is_some_and(|v| !v.is_null() && (field != "background" || v != false))
                {
                    return invalid(
                        field,
                        "Backend stored prompts and background jobs are not enabled.",
                    );
                }
            }
        }
        if api==Api::Responses && !has_media && turn.is_some() { has_media=detect(&body); }
        let prepare = backends::prepare::request_scoped(
            &mut body,
            &model,
            api,
            binding,
            scope,
            &app.media,
            binding.history_owner(&model) == "shim",
            &mut reservation,
        );
        let mut labels = if has_media {
            crate::media::FETCH_REQUEST_ID.scope(obs.id.to_string(), prepare).await?
        } else {
            prepare.await?
        };
        labels.extend(inline_labels);
        if low_temperature {
            backends::sampling::apply(&mut body, &mut labels);
            if let Some(echo) = response_echo.as_mut() {
                echo.canonical_low = true;
            }
        }
        if beta_prefix {
            labels.push("deepseek-beta-prefix".into());
        }
        if optional_hosted_text {
            labels.push("responses-optional-hosted:text-only".into());
        }
        if legacy_functions {
            labels.push("chat-legacy-functions".into());
        }
        if caller.is_some() && binding.target == Target::Legacy && !legacy_cache {
            // The operator must verify the native backend consumes this salt,
            // or disable shared prefix caching before opening this binding.
            let salt = if !anonymous
                && binding.contract(&model).glm()
                && let Some(client) = body["cache_salt"].as_str().filter(|s| !s.is_empty())
            {
                // Preserve a narrower string partition inside the authenticated channel.
                backends::opaque_id(
                    &app.key,
                    "legacy-cache/v1",
                    &[tenant, &binding.namespace, "client-salt", client],
                )
            } else {
                backends::opaque_id(&app.key, "legacy-cache/v1", &[tenant, &binding.namespace])
            };
            body["cache_salt"] = json!(salt);
        }
        let restore = if adapt_tools {
            let history =
                if !binding.protocol_compat() || binding.responses_search_history == Some(false) {
                    tools::HistorySupport::None
                } else if ds41_responses {
                    tools::HistorySupport::SearchAndComputer
                } else if binding.responses_search_history == Some(true) {
                    tools::HistorySupport::Search
                } else {
                    tools::HistorySupport::None
                };
            let (r, tool_labels) =
                tools::prepare_with_history(&mut body, history, &additional_tools, ds41_responses)?;
            labels.extend(tool_labels);
            r
        } else {
            None
        };
        if let Some(session) = &reasoning_session {
            session.restore(&mut body, &mut reservation, ds41_responses).await?;
        }
        if anonymous || legacy_cache {
            plain_compat::finish_wire(
                &mut body,
                api,
                binding.target,
                (!legacy_cache).then_some(tenant),
            );
        }
        let route_key = binding.route_key(bound.session.as_deref(), &obs.id);
        let up = forward
            .map_or_else(
                || rules.route(&model, route_key, ""),
                |(_, entry)| entry.origin.as_str(),
            )
            .to_owned();
        Ok((body, labels, restore, turn, up, legacy_functions, has_media))
    })
    .await?;
    let (mut body, labels, restore, turn, up, legacy_functions, has_media) = prepared;
    obs.stream = body["stream"] == true;
    let forced_tool_intro = obs.stream
        && api == Api::Messages
        && binding.deepseek_stateless_compat
        && body["tool_choice"]["type"] == "any";
    let kimi_summary = api == Api::Responses
        && family == Family::Kimi
        && crate::protocol::kimi_summary::requested(&body);
    obs.max_tokens = ["max_tokens", "max_completion_tokens", "max_output_tokens"]
        .into_iter()
        .find_map(|k| body.get(k).filter(|v| !v.is_null()))
        .map_or("-".into(), Value::to_string);
    obs.upstream = up.clone();
    if let Some(caller) = &caller {
        force_usage(&mut body, api, caller);
    }
    obs.diagnostic
        .prepared(&body, api, binding.target == Target::Router);
    let include = body["stream_options"]["include_usage"] == true;
    if let Some(check) = &check {
        obs.upstream = "moderation_input".into();
        obs.diagnostic.stage = "moderation_input";
        obs.stage("moderation_input");
        if wait(preparation_deadline, check.blocked(&app, &check.input)).await? {
            obs.upstream = "moderation_blocked".into();
            let value = moderation::refusal(grant, None);
            obs.usage.observe(&value, api);
            let data = moderation::encode(&value, obs.stream, include)?;
            obs.outbytes = data.len();
            app.metrics
                .output_bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            let response = Response::builder()
                .header("x-request-id", header(&obs.id))
                .header("x-tokmo-request-id", header(&obs.id))
                .header(
                    "content-type",
                    if obs.stream {
                        "text/event-stream"
                    } else {
                        "application/json"
                    },
                )
                .body(Body::from(data))
                .map_err(|_| ApiError::backend())?;
            return Ok((response, None));
        }
        // Request a complete message upstream, even for an SSE client.
        obs.upstream = up.clone();
        body["stream"] = json!(false);
        body.as_object_mut().unwrap().remove("stream_options");
        bound
            .headers
            .insert("accept", HeaderValue::from_static("application/json"));
    }
    let has_media = has_media || (app.bandwidth.is_some() && api==Api::Responses && media::has_payload(binding.contract(&model),&body,api,ds41_responses));
    let mut media_api = None;
    if let Some(policy) = binding.prefill_admission.get(&up) {
        use crate::config::prefill::MediaPolicy;
        let media_policy = if !has_media {
            None
        } else if family == Family::Kimi && binding.target == Target::Router && policy.kimi_media {
            Some(MediaPolicy::Kimi)
        } else if family == Family::DeepSeek && binding.target == Target::Dynamo && policy.ds_media {
            Some(MediaPolicy::DeepSeek)
        } else {
            None
        };
        if (!has_media || media_policy.is_some())
            && let Some(value) = policy.header(|| {
                let name = binding.session_affinity_header.as_deref().unwrap_or("x-session-id");
                let session = backends::logical_session_key(&parts.headers, Some(name)).ok().flatten();
                crate::config::prefill::cohort(
                    &app.key, tenant, &binding.namespace, session.as_deref().unwrap_or(&obs.id),
                )
            })
        {
            media_api = media_policy.map(|kind| (api, kind));
            bound.headers.insert(crate::config::prefill::HEADER, value);
        }
    }
    let upstream = Dispatch {
        up: &up,
        path,
        beta_chat,
        has_media,
        media_api,
        check_origin: rules.hot_backend_origins.is_some(),
        preparation_deadline,
    }
    .send(&app, obs, body, reservation, turn.as_ref(), bound.headers)
    .await?;
    ResponsePlan {
        route,
        include,
        forced_tool_intro,
        kimi_summary,
        legacy_functions,
        restore,
        turn,
        reasoning_session,
        response_echo,
        check,
        client_fields,
        deadlines,
    }
    .project(obs, upstream, &up, labels)
    .await
}
mod stages;
use stages::{Deadlines, Dispatch, ParsedRequest, RequestRoute, ResponsePlan, parse_request};
async fn read_response(
    up: &mut reqwest::Response,
    obs: &mut Observation,
    limit: usize,
    deadline: Option<Instant>,
    idle: Option<Duration>,
    mut reservation: Option<&mut Reservation>,
) -> Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    while let Some(chunk) = next_chunk(up, &obs.id, deadline, idle).await? {
        if !chunk.is_empty() {
            obs.first_ms
                .upstream_byte
                .get_or_insert_with(|| obs.start.elapsed().as_millis() as u64);
        }
        if out.len() + chunk.len() > limit {
            if limit == 65536 {
                out.extend_from_slice(&chunk[..limit - out.len()]);
                return Ok((out, true));
            } else {
                return Err(ApiError::backend());
            }
        }
        if let Some(r) = reservation.as_deref_mut() {
            r.resize((out.len() + chunk.len()) * 8 + 65536)?;
        }
        out.extend(chunk);
    }
    Ok((out, false))
}
async fn next_chunk(
    up: &mut reqwest::Response,
    request_id: &str,
    deadline: Option<Instant>,
    idle: Option<Duration>,
) -> Result<Option<Bytes>> {
    let end = match (deadline, idle) {
        (Some(d), Some(idle)) => Some(d.min(Instant::now() + idle)),
        (None, Some(idle)) => Some(Instant::now() + idle),
        (d, _) => d,
    };
    wait(end, async {
        up.chunk()
            .await
            .map_err(|e| transport(e, request_id, "upstream_read"))
    })
    .await
}
mod streaming;
use streaming::stream_response;
pub fn peer_router(app: Arc<App>) -> Router {
    Router::new()
        .route(history::PEER_PATH, post(peer))
        .with_state(app)
}
async fn peer(State(app): State<Arc<App>>, request: Request) -> Response {
    let Some(cluster) = &app.history else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(_permit) = cluster.peer_slots.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (parts, body) = request.into_parts();
    let result = tokio::time::timeout(Duration::from_secs(12), async {
        let payload = axum::body::to_bytes(body, history::MAX_HISTORY + 8192)
            .await
            .map_err(|_| history::too_large())?;
        cluster.peer_request(&parts.headers, &payload).await
    })
    .await;
    match result {
        Ok(Ok(value)) => (
            [("content-type", "application/json")],
            history::encode(&value),
        )
            .into_response(),
        Ok(Err(e)) => StatusCode::from_u16(e.status)
            .unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
            .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

mod shared_diagnostics;
