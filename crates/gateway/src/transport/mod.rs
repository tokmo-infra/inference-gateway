pub mod bandwidth;
pub mod budget;
mod conversations;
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
#[cfg(feature = "wan-zstd")]
mod wan_zstd;
pub mod tls;
pub mod tls_callers;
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

pub struct Inflight(InflightMode);

enum InflightMode {
    Limited { limit: usize, slots: Arc<Semaphore> },
    Unlimited(Arc<AtomicUsize>),
}

impl Inflight {
    pub fn new(limit: usize) -> Self {
        Self(if limit == 0 {
            InflightMode::Unlimited(Arc::new(AtomicUsize::new(0)))
        } else {
            InflightMode::Limited {
                limit,
                slots: Arc::new(Semaphore::new(limit)),
            }
        })
    }

    fn limit(&self) -> usize {
        match &self.0 {
            InflightMode::Limited { limit, .. } => *limit,
            InflightMode::Unlimited(_) => 0,
        }
    }

    fn active(&self) -> usize {
        match &self.0 {
            InflightMode::Limited { limit, slots } => limit - slots.available_permits(),
            InflightMode::Unlimited(active) => active.load(Ordering::Relaxed),
        }
    }

    fn try_admit(&self) -> Option<InflightGuard> {
        match &self.0 {
            InflightMode::Limited { slots, .. } => {
                let permit = slots.clone().try_acquire_owned().ok()?;
                Some(InflightGuard::Limited { _permit: permit })
            }
            InflightMode::Unlimited(active) => {
                active.fetch_add(1, Ordering::Relaxed);
                Some(InflightGuard::Unlimited(active.clone()))
            }
        }
    }
}

enum InflightGuard {
    Limited { _permit: OwnedSemaphorePermit },
    Unlimited(Arc<AtomicUsize>),
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if let Self::Unlimited(active) = self {
            active.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn timeout() -> ApiError {
    ApiError {
        status: 504,
        code: "upstream_timeout".into(),
        message: "The upstream service timed out.".into(),
        param: None,
    }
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
    let mut result = if timed_out { timeout() } else { ApiError::backend() };
    let (code, step) = if stage == "upstream_read" {
        ("upstream_read_failed", "reading the upstream response body")
    } else if e.is_connect() {
        ("upstream_connect_failed", "establishing the upstream connection")
    } else {
        ("upstream_send_failed", "sending the request or waiting for upstream response headers")
    };
    if !timed_out { result.code = code.into(); }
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
fn hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
            | "server"
            | "content-encoding"
    )
}
// Build the HTTP entity once so the archive and caller see the same bytes.
fn error_response(
    error: ApiError,
    api: Api,
    id: &str,
    record: Option<&mut failure_log::Record>,
) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let messages = matches!(api, Api::Messages | Api::CountTokens);
    let mut envelope = error.envelope(messages);
    if api == Api::Messages && matches!(error.status, 400 | 422) {
        envelope["error"]["request_id"] = json!(id);
    }
    if messages && status == StatusCode::BAD_REQUEST && error.param.is_some() {
        envelope["error"]["param"] = json!(error.param);
    }
    let data = json_bytes(envelope);
    let mut response =
        (status, [("content-type", "application/json")], data.clone()).into_response();
    response.headers_mut().insert("x-request-id", header(id));
    response
        .headers_mut()
        .insert("x-tokmo-request-id", header(id));
    if messages && status == StatusCode::BAD_REQUEST {
        response.headers_mut().insert("x-tokmo-error-code", header(&error.code));
    }
    response
        .headers_mut()
        .insert("server", HeaderValue::from_static("tokmo"));
    if error.status == 429 || (error.status == 503 && matches!(error.code.as_str(), "gateway_capacity_exceeded" | "history_unavailable" | "media_worker_unavailable" | "media_queue_full" | "media_queue_timeout")) {
        response
            .headers_mut()
            .insert("retry-after", HeaderValue::from_static("1"));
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
    fn caller_metrics(&self, listener: ingress::Listener) -> Option<&Arc<tls_callers::Metrics>> {
        self.tls_callers
            .as_ref()
            .filter(|_| listener == ingress::Listener::Tls)
    }
}
struct Observation {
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
            let src = if self.usage.seen() {
                "upstream"
            } else if status == 499 {
                if self.http_status.is_some() {
                    "client_abort"
                } else {
                    "client_gone"
                }
            } else if self.http_status == Some(200) && status != 200 {
                "upstream_abort"
            } else if status == 200 {
                "missing"
            } else {
                "n/a"
            };
            let err = if status == 499 {
                Some(src)
            } else {
                self.error_code.as_deref()
            };
            ledger.submit(json!({"v": 1, "ts":self.wall_start, "end":ledger::timestamp(), "node":self.node,
                "rid": self.id,"caller":caller.name(),"auth":caller.auth,"listener":caller.listener.label(),"api":api,
                "model":self.model,"upstream":failure_log::safe_route(&self.upstream),"stream":self.stream,"stream_input":self.stream_input,"status":status,"err":err,
                "prompt":self.usage.prompt.unwrap_or(0),"cached":self.usage.cached.unwrap_or(0),"cached_measured":self.usage.cached,"completion":self.usage.completion.unwrap_or(0),
                "reasoning":self.usage.reasoning.unwrap_or(0),"usage_src":src,"up_id":self.usage.up_id,"inbytes":self.inbytes,"outbytes":self.outbytes}));
        }
        if status != 200 {
            if let Some((app, mut record)) = self.failure.take() {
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
        }
        if status == 499 {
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
                ApiError {
                    status: 405,
                    code: "method_not_allowed".into(),
                    message: "Method is not allowed.".into(),
                    param: None,
                },
                Some(method),
            )
        }
        Ok(None) => (
            ApiError {
                status: 503,
                code: "caller_config_unavailable".into(),
                message: "Caller configuration is unavailable.".into(),
                param: None,
            },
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
    let error = ApiError {
        status: status.as_u16(),
        code: code.into(),
        message: status
            .canonical_reason()
            .unwrap_or("Request rejected")
            .into(),
        param: None,
    };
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
        return Err(ApiError {
            status: 404,
            code: "path_not_allowed".into(),
            message: "Path is not allowed.".into(),
            param: None,
        });
    }
    Ok(Some(caller))
}
async fn health(State(app): State<Arc<App>>) -> Json<Value> {
    let rules = app.rules.load();
    Json(
        json!({"ok":true,"runtime":"rust","pid":std::process::id(),"workers":app.workers,"model_routes":rules.model_routes,"hot_backend_generation":rules.hot_backend_origins.as_ref().map(|h| h.generation),"max_inflight":app.inflight.limit(),"inflight":app.inflight.active(),"request_memory_bytes":app.body_budget.used(),"stream_memory_bytes":app.stream_budget.used()}),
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
        caller
            .as_ref()
            .is_none_or(|c| match rules.forwarding(m) {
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
            return Err(ApiError {
                status: 404,
                code: "model_not_found".into(),
                message: "The requested model is not available.".into(),
                param: None,
            });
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
    let caller = match authorization {
        Ok(caller) => caller,
        Err(error) => {
            diagnostic.stage = "authentication";
            let status = error.status;
            if let Some(record) = &mut failure {
                record.stage("authentication");
                record.error(&error);
            }
            let response = error_response(error.clone(), api, &id, failure.as_mut());
            submit_rejection(&app, failure.take(), status);
            diagnostic.http_status = Some(status);
            diagnostic.local(&error);
            diagnostic.emit(
                &id,
                request.uri().path(),
                "-",
                error.status,
                start.elapsed().as_millis(),
            );
            return response;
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
            let status = error.status;
            if let (Some(m), Some(c)) = (monitor, &caller) {
                m.reject(c.name(), tls_callers::reason(&error, "admission"));
            }
            if let Some(record) = &mut failure {
                record.stage("admission");
                record.error(&error);
            }
            let response = error_response(error.clone(), api, &id, failure.as_mut());
            submit_rejection(&app, failure.take(), status);
            diagnostic.http_status = Some(status);
            diagnostic.local(&error);
            diagnostic.emit(
                &id,
                request.uri().path(),
                "-",
                error.status,
                start.elapsed().as_millis(),
            );
            return response;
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
            let status = error.status;
            if let Some(record) = &mut failure {
                record.stage("admission");
                record.error(&error);
            }
            let response = error_response(error.clone(), api, &id, failure.as_mut());
            submit_rejection(&app, failure.take(), status);
            diagnostic.http_status = Some(status);
            diagnostic.local(&error);
            diagnostic.emit(
                &id,
                request.uri().path(),
                "-",
                error.status,
                start.elapsed().as_millis(),
            );
            return response;
        }
    };
    app.metrics.started.fetch_add(1, Ordering::Relaxed);
    let observation = Observation {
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
    ApiError {
        status: 413,
        code: "request_too_large".into(),
        message: "Request body is too large.".into(),
        param: None,
    }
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
        reservation.resize_wait(len.saturating_mul(8) + 65536).await?;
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
                    "upstream_send" => error.message = "The request timed out before the model service returned response headers.".into(),
                    "upstream_read" => error.message = "The request timed out while reading the model response.".into(),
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
    history: Option<history::events::Events>,
    reservation: Reservation,
    deadline: Option<Instant>,
    idle: Option<Duration>,
}
async fn process_inner(
    app: Arc<App>,
    request: Request,
    api: Api,
    obs: &mut Observation,
) -> Result<(Response, Option<StreamState>)> {
    let (parts, body) = request.into_parts();
    let rules = app.rules.load_full();
    let mut reservation = app.body_budget.reservation();
    obs.diagnostic.stage = "request_read";
    obs.stage("read_request");
    let caller = obs.caller.clone();
    let canary = parts.extensions.get::<maintenance_canary::Canary>();
    let cap = caller
        .as_ref()
        .map_or(256 * 1024 * 1024, ingress::VerifiedCaller::body_limit)
        .min(rules.media_limits.map_or(usize::MAX, |l| l.body_mib << 20))
        .min(if canary.is_some() { maintenance_canary::BODY_CAP } else { usize::MAX });
    if let Some(n) = content_length(&parts.headers) {
        if n > cap as u64 {
            return Err(body_too_large());
        }
        if let Some(tx) = &mut obs.tls_request {
            tx.read_bytes(n as usize)?;
        }
    }
    let listener_upload_seconds = caller.as_ref().map_or(900, ingress::VerifiedCaller::upload_seconds);
    #[cfg(feature = "wan-zstd")]
    let frame = wan_zstd::classify(&parts.headers, &obs.source, caller.as_ref(), cap)?;
    let mut read = Vec::new();
    let received = wait(
        Some(obs.start + Duration::from_secs(listener_upload_seconds)),
        read_request(
            body,
            &mut reservation,
            cap,
            &mut read,
            obs.tls_request.as_mut(),
        ),
    )
    .await;
    let upload_time = obs.start.elapsed();
    let raw = Bytes::from(read);
    #[cfg(feature = "wan-zstd")]
    let (raw, reservation) = if let Some(frame) = frame {
        // Never send partial compressed data to the JSON diagnostics pipeline.
        if let Err(error) = &received {
            return Err(error.clone());
        }
        let start = Instant::now();
        let len = frame.expanded_bytes(&raw, cap)?;
        if let Some(tx) = &mut obs.tls_request {
            tx.read_bytes(len)?;
        }
        frame.reserve(&mut reservation, len).await?;
        let decoded = cpu(&app, move || frame.unpack(raw, reservation, len)).await?;
        wan_zstd::observe_decode(start.elapsed());
        decoded
    } else {
        (raw, reservation)
    };
    obs.inbytes = raw.len();
    if let Some((_, record)) = &mut obs.failure {
        if received.is_ok() || !raw.is_empty() {
            record.request_body(&raw, received.is_err());
        }
    }
    received?;
    app.metrics
        .input_bytes
        .fetch_add(raw.len() as u64, Ordering::Relaxed);
    app.metrics.observe(0, upload_time);
    obs.diagnostic.stage = "json_parse";
    obs.stage("validate_request");
    let (mut body, mut reservation) = cpu(&app, move || {
        let body: Value = serde_json::from_slice(&raw).map_err(|_| {
            ApiError::bad_request(
                "invalid_json",
                None,
                "Send a valid JSON request body within the supported nesting depth.",
            )
        })?;
        Ok((body, reservation))
    })
    .await?;
    obs.diagnostic.stage = "request_validation";
    if !body.is_object() {
        return Err(ApiError::invalid("", "Request body must be an object."));
    }
    // Validation or media admission can finish the request before a wire body exists.
    // Retain the client flag on those paths. Successful preparation still pins the wire mode.
    // Capture before any compatibility rewrite. Never log arbitrary field values.
    obs.stream_input = match body.get("stream") {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::Bool(true)) => "true",
        Some(Value::Bool(false)) => "false",
        Some(_) => "invalid",
    };
    obs.stream = body["stream"] == true;
    let client_fields = errors::ClientFields::capture(&body);
    if let Some(canary) = canary {
        canary.check(&mut body, &parts.uri)?;
    }
    let managed_conversation = api == Api::Responses && !body["conversation"].is_null();
    let conversation_retry = if managed_conversation {
        let authorized = caller.as_ref().is_some_and(|c| c.listener == ingress::Listener::Tls
            && c.auth == "key" && !c.ephemeral() && !c.legacy_binding_cache()
            && c.history_channel().is_none() && c.path_allowed(conversations::COLLECTION_PATH));
        if !authorized { return Err(history::missing()); }
        if parts.uri.query().is_some() { return Err(ApiError::invalid("conversation", "Query parameters are not supported.")); }
        conversations::validate_turn(&mut body, obs.inbytes)?;
        history::conversation_retry::tokmo_key(&parts.headers, true)?
    } else { None };
    let anonymous = caller
        .as_ref()
        .is_some_and(ingress::VerifiedCaller::ephemeral);

    let requested = body["model"].as_str().ok_or_else(|| ApiError::invalid("model", "Expected a model name."))?;
    let forward = rules.forwarding(requested);
    let model = forward.map_or_else(|| rules.resolve(requested), |(_, entry)| entry.upstream_model.clone());
    let grant = forward.map_or(model.as_str(), |(public, _)| public);
    obs.model = model.clone();
    if caller.as_ref().is_some_and(|c| !c.model_allowed(grant)) {
        return Err(ApiError {
            status: 404,
            code: "model_not_found".into(),
            message: "The requested model is not available.".into(),
            param: Some("model".into()),
        });
    }
    let binding = rules.backend_bindings.get(&model).ok_or_else(|| ApiError {
        status: 404,
        code: "model_not_found".into(),
        message: "The requested model is not available.".into(),
        param: Some("model".into()),
    })?;
    if !binding.endpoints.iter().any(|e| e == api.endpoint()) {
        return Err(ApiError {
            status: 404,
            code: "invalid_value".into(),
            message: "This endpoint is not enabled for this model.".into(),
            param: None,
        });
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
    let family = Family::resolve(&model, binding.model_family.as_deref());
    let beta_chat = parts.uri.path() == DEEPSEEK_BETA_CHAT;
    if beta_chat && (family != Family::DeepSeek || binding.target != Target::Dynamo) {
        return Err(ApiError {
            status: 404,
            code: "invalid_value".into(),
            message: "The beta Chat endpoint is unavailable for this model.".into(),
            param: None,
        });
    }
    if binding.deepseek_stateless_compat && api == Api::Responses {
        crate::models::deepseek_stateless::responses(&mut body, rules.responses_prompt_registry.is_empty())?;
    }
    let echo_controls = binding.protocol_compat()
        && binding.responses_echo_controls.unwrap_or(binding.target == Target::Dynamo);
    let mut response_echo = (api == Api::Responses && echo_controls)
        .then(|| crate::protocol::responses::ResponseEcho::capture(&body));
    let wg_channel = caller
        .as_ref()
        .and_then(|c| c.history_channel())
        .filter(|_| {
            api == Api::Responses
                && matches!(
                    (model.as_str(), binding.target),
                    ("deepseek-v4.1-flash-1017" | "deepseek-v4.1-flash-1214", Target::Dynamo)
                        | ("kimi-k3.1-pro", Target::Router)
                )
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
        && backends::LegacyBindingCache::supports(&model, binding.target);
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
        return Err(ApiError::invalid(
            "store",
            "Anonymous Chat requests cannot request storage.",
        ));
    }
    obs.diagnostic
        .received(&body, api, binding.target == Target::Router);
    let ds41_responses =
        api == Api::Responses && backends::prepare::ds41_dynamo_options(&model, binding);
    // Apply the hot policy after resolving aliases. No channel grant is added:
    // ordinary ingress authorization and inline-only checks still apply.
    if api == Api::Responses && binding.responses_encrypted_reasoning == Some(false)
        && (reasoning_tokens::requested(&body) || reasoning_tokens::has_input(&body))
    {
        return Err(ApiError::invalid("reasoning.encrypted_content",
            "Encrypted reasoning is disabled on this model."));
    }
    let encrypted_reasoning = api == Api::Responses
        && binding.responses_encrypted_reasoning.unwrap_or(ds41_responses || app.reasoning_keys.is_some());
    let restore_reasoning = encrypted_reasoning && reasoning_tokens::has_input(&body);
    if api == Api::Responses && !encrypted_reasoning && reasoning_tokens::has_shim_input(&body) {
        return Err(ApiError::invalid(
            "input.encrypted_content",
            "This encrypted reasoning token is not valid on the selected binding.",
        ));
    }
    if restore_reasoning && (body["store"] != false || !body["previous_response_id"].is_null()) {
        return Err(ApiError::invalid(
            "input.encrypted_content",
            "Send encrypted reasoning as complete inline history with store:false and no previous_response_id.",
        ));
    }
    let stored_prompt = ds41_responses && !body["prompt"].is_null();
    if ds41_responses {
        rules.responses_prompt_registry.apply(
            &mut body,
            || {
                use crate::protocol::prompt_registry::{Tenant, TenantKind};
                if let Some(caller) = caller.as_ref() {
                    // A stored prompt requires a caller registry credential.
                    return (!caller.ephemeral() && caller.auth == "key")
                        .then(|| Tenant(TenantKind::IngressCaller, caller.name()));
                }
                app.prompt_edge_identity.as_ref()?.tenant(&parts.headers)
            },
            &mut reservation,
        )?;
    }
    if stored_prompt || restore_reasoning || (encrypted_reasoning && reasoning_tokens::requested(&body)) {
        // Private features only accept fully inline, synchronous input on every listener.
        plain_compat::reject_backend_references(&body["input"])?;
        if !body["prompt"].is_null() {
            return Err(ApiError::invalid("prompt", "A private Responses request cannot use an upstream stored prompt."));
        }
        if body.get("background").is_some_and(|v| !v.is_null() && v != false) {
            return Err(ApiError::invalid("background", "Private Responses features require a synchronous request."));
        }
        if body.get("store").is_some_and(|v| v != false)
            || [
                "previous_response_id",
                "conversation",
                "previous_input_messages",
            ]
            .iter()
            .any(|k| !body[*k].is_null())
        {
            return Err(ApiError::invalid(
                "store",
                "Use store:false and inline input with this feature.",
            ));
        }
        body["store"] = json!(false);
    }
    if family == Family::Kimi && obs.inbytes > crate::models::kimi::MAX_BODY_BYTES
        && binding.media_inputs.get(api.endpoint()).and_then(|p| p.limits).is_none() {
        return Err(ApiError {
            status: 413,
            code: "request_too_large".into(),
            message: "Request body exceeds the 150 MB limit.".into(),
            param: None,
        });
    }
    let tenant = caller.as_ref().map(|c| c.tenant(&app.tenant, &app.key));
    let tenant = tenant.as_deref().unwrap_or(&app.tenant);
    if let Some(c) = &caller {
        if obs.inbytes > c.non_media_body_limit()
            && (family != Family::DeepSeek || !media::has_large_inline_image(&body, api, ds41_responses))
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
        if api == Api::Chat && body["stream"] == true && c.include_usage() {
            if !body["stream_options"].is_object() {
                body["stream_options"] = json!({});
            }
            if let Some(options) = body["stream_options"].as_object_mut() {
                options.insert("include_usage".into(), json!(true));
            }
        }
    }
    let mut deadline = binding
        .timeout_seconds
        .map(|t| obs.start + Duration::from_secs_f64(t));
    if managed_conversation {
        let limits = history::limits();
        let seconds = if body["stream"] == true { limits.stream } else { limits.nonstream };
        let limit = obs.start + Duration::from_secs(seconds);
        deadline = Some(deadline.map_or(limit, |d| d.min(limit)));
    }
    let idle = (family == Family::Kimi).then(|| Duration::from_secs(900));
    let mut preparation_deadline = match (deadline, idle) {
        (Some(d), Some(idle)) => Some(d.min(obs.start + idle)),
        (None, Some(idle)) => Some(obs.start + idle),
        (d, _) => d,
    };
    if managed_conversation {
        let limit = obs.start + Duration::from_secs(history::limits().prepare);
        preparation_deadline = Some(preparation_deadline.map_or(limit, |d| d.min(limit)));
    }
    let mut scope = backends::BindingScope::new(tenant, &app.key);
    if caller.is_some() && !anonymous {
        scope.deployment_cache_tenant = Some(&app.tenant);
    }
    if legacy_cache {
        scope.legacy_cache = Some(app.legacy_cache.as_ref().ok_or_else(ApiError::backend)?);
    }
    let low_temperature = binding.sampling_canary.as_ref().is_some_and(|policy| {
        let plain_deployment = caller.as_ref()
            .filter(|c| c.ephemeral())
            .map(|_| app.tenant.as_str());
        policy.select(&body, obs.inbytes, api, &parts.headers, scope, binding, plain_deployment)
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
    let public_tls = caller
        .as_ref()
        .is_some_and(|c| c.listener == ingress::Listener::Tls);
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
    let mut reasoning_session =
        if encrypted_reasoning && (reasoning_tokens::requested(&body) || restore_reasoning) {
            let counters = &app.metrics.reasoning;
            // Pin one immutable keyring for the entire request, including SSE completion.
            let keys = app.reasoning_keys.as_ref().ok_or_else(|| {
                counters.unavailable.fetch_add(1, Ordering::Relaxed);
                reasoning_tokens::unavailable()
            })?.load_full();
            let caller_id = match caller.as_ref() {
                // Registered ingress sources already passed listener, peer, path and
                // model ACLs. Model-scoped inline tokens grant no stored history access.
                Some(c) if keys.model_scope() || (public_tls && c.auth == "key" && !c.ephemeral()) => {
                    format!("ingress-caller:{}", c.name())
                }
                None => {
                    let tenant = app
                        .prompt_edge_identity
                        .as_ref()
                        .and_then(|identity| identity.tenant(&parts.headers))
                        .ok_or_else(|| counters.denied())?;
                    format!("signed-edge:{}", tenant.1)
                }
                _ => return Err(counters.denied()),
            };
            Some(keys.session(
                &caller_id,
                &model,
                &bound.scope,
                reasoning_tokens::requested(&body),
                counters.clone(),
            )?)
        } else {
            None
        };
    let check = if api == Api::Chat {
        moderation::take(rules.moderation_routes.get(grant), &mut body)?
    } else { None };
    let prepared = wait(preparation_deadline, async {
        let optional_hosted_text = ds41_responses && binding.responses_optional_hosted_text
            && !managed_conversation && !stored_prompt && tools::optional_hosted::apply(&mut body);
        let beta_prefix = beta_chat && crate::models::deepseek::prepare_beta_prefix(&mut body)?;
        let legacy_functions = api == Api::Chat
            && binding.target == Target::Dynamo
            && binding.protocol_compat()
            && legacy_chat::prepare_request(&mut body)?;
        // Media type is known only after JSON parsing. Charge its received payload
        // before processing, then pace its outgoing body; never throttle text-only input.
        // Aggregate request memory admission bounds uploads waiting for this budget.
        let mut has_media = media::has_payload(&body, api, ds41_responses);
        if has_media {
            if let Some(bandwidth) = &app.bandwidth {
                bandwidth.take(obs.inbytes).await;
            }
        }
        let mut turn = None;
        if managed_conversation {
            let caller = caller.as_ref().ok_or_else(history::unavailable)?;
            let cluster = app.history.as_ref().filter(|c| c.supports_conversations()
                && (app.history_models.contains("*") || app.history_models.contains(&model.to_lowercase())))
                .ok_or_else(history::unavailable)?;
            let owner = conversations::owner(&app, caller, cluster)?;
            let scope = cluster.contract_scope(&bound.scope);
            bound.headers.remove("idempotency-key");
            turn = Turn::prepare_managed(cluster.clone(), &mut body, &model, &owner, &scope, Some(app.body_budget.reservation()),conversation_retry).await?;
        } else if api == Api::Responses && !anonymous_response {
            // Native backends may use a shared history. Only public Shim-owned
            // history has a verified per-channel authorization boundary.
            if caller.is_some() && binding.history_owner(&model) == "backend" {
                if !body["previous_response_id"].is_null()
                    || !body["conversation"].is_null()
                    || !body["previous_input_messages"].is_null()
                {
                    return Err(history::missing());
                }
                body["store"] = json!(false);
            }
            if body["previous_response_id"]
                .as_str()
                .is_some_and(|s| s.starts_with("resp_shim_"))
                && binding.history_owner(&model) != "shim"
            {
                return Err(history::missing());
            }
            if binding.history_owner(&model) == "shim" {
                for key in ["conversation", "previous_input_messages"] {
                    if !body[key].is_null() {
                        return Err(ApiError::invalid(
                            key,
                            "This history parameter is not supported by the selected binding.",
                        ));
                    }
                }
                if let Some(cluster) = app.history.as_ref().filter(|_| {
                    app.history_models.contains("*")
                        || app.history_models.contains(&model.to_lowercase())
                }) {
                    // Unified ingress already includes its authenticated caller
                    // in bound.scope; legacy delegation supplies a signed proof.
                    let scope = if let Some(channel) = wg_channel {
                        if body
                            .get("previous_response_id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| {
                                history::parse_id(id).is_none_or(|(owner, _)| owner != cluster.node)
                            })
                        {
                            return Err(history::missing());
                        }
                        let mut parts = vec![app.tenant.as_str()];
                        let purpose = match channel {
                            ingress::HistoryChannel::PythonCredential(digest) => {
                                parts.push(digest);
                                "wg-python-credential-history/v1"
                            }
                            ingress::HistoryChannel::PythonPeer(peer) => {
                                parts.push(peer);
                                "wg-python-peer-history/v1"
                            }
                            ingress::HistoryChannel::Local(label) => {
                                // Preserve the original row-local partition byte for byte.
                                parts.extend([caller.as_ref().unwrap().name(), label.as_str()]);
                                "wg-local-history/v1"
                            }
                            ingress::HistoryChannel::Shared(label) => {
                                parts.push(label);
                                "wg-shared-history/v1"
                            }
                        };
                        parts.extend([
                            model.as_str(),
                            &binding.namespace,
                            &binding.profile,
                            &binding.version,
                            binding.id.as_deref().unwrap_or(&model),
                        ]);
                        let partition = backends::opaque_id(&app.key, purpose, &parts);
                        cluster.contract_scope(&partition)
                    } else if binding.history_require_identity
                        && caller.is_none()
                        && (body["store"] != false || !body["previous_response_id"].is_null())
                    {
                        cluster.signed_contract_scope(&bound.scope, &parts.headers)?
                    } else {
                        cluster.contract_scope(&bound.scope)
                    };
                    turn = Turn::prepare(
                        cluster.clone(),
                        &mut body,
                        &model,
                        &parts.headers,
                        Some(&scope),
                    )
                    .await?;
                } else if body["store"] != false || !body["previous_response_id"].is_null() {
                    return Err(history::unavailable());
                }
                body.as_object_mut().unwrap().remove("previous_response_id");
                body.as_object_mut()
                    .unwrap()
                    .remove("previous_input_messages");
            }
        }
        // Shim-owned history has already been authorized and expanded. A shared prefix
        // never authorizes a native backend to resolve stored items, prompts or async jobs.
        if legacy_cache && public_tls && api == Api::Responses {
            plain_compat::reject_backend_references(&body["input"])?;
            for field in ["prompt", "background"] {
                if body
                    .get(field)
                    .is_some_and(|v| !v.is_null() && (field != "background" || v != false))
                {
                    return Err(ApiError::invalid(
                        field,
                        "Backend stored prompts and background jobs are not enabled.",
                    ));
                }
            }
        }
        has_media |= media::has_payload(&body, api, ds41_responses);
        let mut labels = backends::prepare::request_scoped(
            &mut body,
            &model,
            api,
            binding,
            scope,
            &app.media,
            binding.history_owner(&model) == "shim",
            &mut reservation,
        )
        .await?;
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
                && crate::models::glm::supports(&model)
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
        let restore = if api == Api::Responses && binding.responses_tools_compat.unwrap_or(true) {
            let history = if !binding.protocol_compat() || binding.responses_search_history == Some(false) {
                tools::HistorySupport::None
            } else if ds41_responses {
                tools::HistorySupport::SearchAndComputer
            } else if binding.responses_search_history == Some(true) {
                tools::HistorySupport::Search
            } else {
                tools::HistorySupport::None
            };
            let (r, tool_labels) = tools::prepare_with_history(&mut body, history)?;
            labels.extend(tool_labels);
            r
        } else {
            None
        };
        if let Some(session) = &reasoning_session {
            session.restore(&mut body, &mut reservation, ds41_responses)?;
        }
        if anonymous || legacy_cache {
            plain_compat::finish_wire(
                &mut body,
                api,
                binding.target,
                (!legacy_cache).then_some(tenant),
            );
        }
        let up = forward.map_or_else(
            || rules.route(&model, bound.session.as_deref().unwrap_or(""), ""),
            |(_, entry)| entry.origin.as_str(),
        ).to_owned();
        Ok((body, labels, restore, turn, up, legacy_functions, has_media))
    })
    .await?;
    let (mut body, labels, restore, turn, up, legacy_functions, has_media) = prepared;
    obs.stream = body["stream"] == true;
    let forced_tool_intro = obs.stream && api == Api::Messages && binding.deepseek_stateless_compat
        && body["tool_choice"]["type"] == "any";
    let kimi_summary = api == Api::Responses
        && family == Family::Kimi
        && crate::protocol::kimi_summary::requested(&body);
    obs.max_tokens = ["max_tokens", "max_completion_tokens", "max_output_tokens"]
        .into_iter()
        .find_map(|k| body.get(k).filter(|v| !v.is_null()))
        .map_or("-".into(), Value::to_string);
    obs.upstream = up.clone();
    if api == Api::Chat
        && obs.stream
        && caller
            .as_ref()
            .is_some_and(ingress::VerifiedCaller::include_usage)
    {
        if !body["stream_options"].is_object() {
            body["stream_options"] = json!({});
        }
        body["stream_options"]["include_usage"] = json!(true);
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
            app.metrics.output_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
            let response = Response::builder()
                .header("x-request-id", header(&obs.id))
                .header("x-tokmo-request-id", header(&obs.id))
                .header("content-type", if obs.stream { "text/event-stream" } else { "application/json" })
                .body(Body::from(data)).map_err(|_| ApiError::backend())?;
            return Ok((response, None));
        }
        // Request a complete message upstream, even for an SSE client.
        obs.upstream = up.clone();
        body["stream"] = json!(false);
        body.as_object_mut().unwrap().remove("stream_options");
        bound.headers.insert("accept", HeaderValue::from_static("application/json"));
    }
    let has_media = has_media || media::has_payload(&body, api, ds41_responses);
    let replay_guard = turn.as_ref().and_then(Turn::serialization_guard);
    let payload = cpu(&app, move || {
        let _replay_guard = replay_guard;
        budget::serialize_request(body, reservation)
    }).await?;
    app.metrics.observe(2, obs.start.elapsed());
    let sent = Instant::now();
    let upstream = up.trim_end_matches('/');
    let url = if beta_chat {
        // Keep the listener's existing query policy: verified channels strip
        // it, and direct LAN requests only keep it after query validation.
        let suffix = path
            .strip_prefix(DEEPSEEK_BETA_CHAT)
            .ok_or_else(ApiError::backend)?;
        format!("{upstream}/v1/chat/completions{suffix}")
    } else {
        format!("{upstream}{path}")
    };
    let length = payload.len();
    if let Some(tx) = &mut obs.tls_request {
        tx.prepared_bytes(length);
    }
    let payload = if let Some(bandwidth) = app.bandwidth.clone().filter(|_| has_media) {
        let stream = async_stream::stream! {for offset in (0..payload.len()).step_by(16384){let end=(offset+16384).min(payload.len());bandwidth.take(end-offset).await;yield Ok::<Bytes,std::io::Error>(payload.slice(offset..end));}};
        reqwest::Body::wrap_stream(stream)
    } else {
        reqwest::Body::from(payload)
    };
    obs.diagnostic.stage = "upstream_send";
    obs.stage("upstream_send");
    if let Some(tx) = &mut obs.tls_request {
        tx.upstream();
    }
    let mut upstream = wait(preparation_deadline, async {
        if rules.hot_backend_origins.is_some() {
            // Consult the request's snapshot even if a reload has removed this origin.
            let verify = app.selected_origin_check.as_ref().ok_or_else(ApiError::backend)?;
            verify(&up).map_err(|error| {
                eprintln!("hot backend dispatch refused: {error}");
                ApiError::backend()
            })?;
        }
        app.client
            .post(url)
            .headers(bound.headers)
            .header("content-type", "application/json")
            .header("content-length", length)
            .body(payload)
            .send()
            .await
            .map_err(|e| transport(e, &obs.id, "upstream_send"))
    })
    .await?;
    app.metrics.observe(3, sent.elapsed());
    let status = upstream.status();
    if let Some(tx) = &mut obs.tls_request {
        tx.response_status(status.as_u16());
    }
    obs.diagnostic
        .upstream_headers(status.as_u16(), upstream.headers());
    obs.usage.up_id = upstream
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| {
            s.len() <= 256
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        })
        .map(str::to_owned);
    obs.stage("upstream_response");
    if let Some((_, record)) = &mut obs.failure {
        record.upstream_headers(upstream.headers());
        record.put("upstream_status", json!(status.as_u16()));
        for name in ["x-request-id", "x-tokmo-request-id"] {
            if let Some(v) = upstream.headers().get(name).and_then(|v| v.to_str().ok()) {
                record.put("upstream_request_id", json!(clean(v)));
                break;
            }
        }
    }
    let mut response = Response::builder().status(status);
    let headers = response.headers_mut().unwrap();
    let nominated: Vec<_> = upstream
        .headers()
        .get_all("connection")
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    for (name, value) in upstream.headers() {
        if !hop(name.as_str())
            && !nominated.iter().any(|s| s == name.as_str())
            && !(public_tls && name.as_str().replace('_', "-").starts_with("x-shim-"))
        {
            headers.append(name, value.clone());
        }
    }
    headers.insert("x-request-id", header(&obs.id));
    headers.insert("x-tokmo-request-id", header(&obs.id));
    if !public_tls {
        headers.insert("x-shim-applied", header(&labels.join(",")));
    }
    headers.insert("server", HeaderValue::from_static("tokmo"));
    if caller.is_none()
        && obs
            .source
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| match ip {
                std::net::IpAddr::V4(v) => v.is_private() || v.is_loopback(),
                std::net::IpAddr::V6(v) => v.is_loopback() || v.is_unique_local(),
            })
    {
        headers.insert("x-shim-route", header(&up));
    }
    if !status.is_success() {
        if managed_conversation && matches!(status, StatusCode::NOT_FOUND | StatusCode::CONFLICT) {
            // Only the authority may report missing conversations or turn conflicts.
            return Err(history::unavailable());
        }
        obs.diagnostic.stage = "upstream_http_error";
        let (raw, clipped) = read_response(
            &mut upstream,
            &obs.id,
            65536,
            deadline.or(Some(Instant::now() + Duration::from_secs(10))),
            idle,
            None,
        )
        .await?;
        let raw = Bytes::from(raw);
        obs.diagnostic.upstream_body(&raw, api);
        let mut error = errors::from_http_with_fields(status.as_u16(), &raw, api, clipped, &client_fields).error;
        // Keep the official 422 parameter-error status on the Flash Messages binding.
        if status == 422 && error.status == 400 && api == Api::Messages
            && model == "deepseek-v4.1-flash-1214"
            && backends::prepare::ds41_dynamo_options(&model, binding)
        {
            error.status = 422;
        }
        obs.error_code = Some(error.code.clone());
        if let Some((_, record)) = &mut obs.failure {
            record.stage("upstream_http");
            record.error(&error);
            record.upstream_body(&raw, clipped);
        }
        if status == 400 || status == 422 && matches!(error.status, 400 | 422) {
            let messages = matches!(api, Api::Messages | Api::CountTokens);
            let mut envelope = error.envelope(messages);
            if messages {
                envelope["error"]["param"] = json!(error.param);
            }
            envelope["error"]["request_id"] = json!(obs.id);
            let data = json_bytes(envelope);
            let mut output = (
                StatusCode::from_u16(error.status).unwrap(),
                [("content-type", "application/json")],
                data.clone(),
            )
                .into_response();
            output.headers_mut().insert("x-request-id", header(&obs.id));
            output
                .headers_mut()
                .insert("x-tokmo-request-id", header(&obs.id));
            if messages && matches!(error.status, 400 | 422) {
                output
                    .headers_mut()
                    .insert("x-tokmo-error-code", header(&error.code));
            }
            capture_response(obs.failure.as_mut().map(|(_, r)| r), &output, &data);
            return Ok((output, None));
        }
        return Ok((
            error_response(error, api, &obs.id, obs.failure.as_mut().map(|(_, r)| r)),
            None,
        ));
    }
    let cache_writes = if family == Family::Kimi && api == Api::Chat {
        crate::protocol::cache_usage::CacheWrites::from_headers(upstream.headers())
    } else {
        None
    };
    let sse = upstream
        .headers()
        .get("content-type")
        .and_then(|s| s.to_str().ok())
        .is_some_and(|s| s.to_ascii_lowercase().starts_with("text/event-stream"));
    if managed_conversation {
        let mime = upstream.headers().get("content-type").and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next()).unwrap_or("").trim();
        let expected = if obs.stream { "text/event-stream" } else { "application/json" };
        if status != StatusCode::OK || !mime.eq_ignore_ascii_case(expected) { return Err(ApiError::backend()); }
    }
    if check.is_some() && (sse || status != StatusCode::OK) { return Err(ApiError::backend()); }
    let kimi_stateless = api == Api::Responses
        && family == Family::Kimi
        && binding.history_owner(&model) == "stateless";
    let kimi_router_chat =
        api == Api::Chat && family == Family::Kimi && binding.target == Target::Router;
    if sse {
        if api == Api::CountTokens {
            return Err(ApiError::backend());
        }
        let mut reservation = app.stream_budget.reservation();
        reservation.resize(65536)?;
        let mut projector = Projector::new(
            api,
            binding.target != Target::Dynamo,
            family == Family::DeepSeek,
            include,
        );
        projector.kimi_router_chat = kimi_router_chat;
        if forced_tool_intro { projector.enable_forced_tool_intro(); }
        projector.kimi_summary = kimi_summary;
        projector.cache_writes = cache_writes;
        if kimi_stateless {
            projector.response_metadata = crate::models::kimi::stateless_response_metadata();
        }
        if anonymous_response {
            plain_compat::stateless_metadata(&mut projector.response_metadata);
        }
        projector.reasoning_session = reasoning_session;
        projector.response_echo = response_echo;
        projector.legacy_chat = legacy_functions.then(legacy_chat::LegacyChatStream::default);
        return Ok((
            response
                .body(Body::empty())
                .map_err(|_| ApiError::backend())?,
            Some(StreamState {
                upstream,
                projector,
                tools: restore.map(ToolStream::new),
                history: turn.map(history::events::Events::new),
                reservation,
                deadline,
                idle,
            }),
        ));
    }
    let mut reservation = app.stream_budget.reservation();
    obs.diagnostic.stage = "upstream_read";
    let (raw, _) = read_response(
        &mut upstream,
        &obs.id,
        (if managed_conversation { 16 } else { 64 }) * 1024 * 1024,
        deadline,
        idle,
        Some(&mut reservation),
    )
    .await?;
    let raw = Bytes::from(raw);
    if let Some((_, record)) = &mut obs.failure {
        record.upstream_body(&raw, false);
    }
    let dynamo = binding.target == Target::Dynamo;
    let shim_history = binding.history_owner(&model) == "shim";
    obs.diagnostic.stage = "response_projection";
    let (mut value, measured) = cpu(&app, move || {
        let mut value: Value = serde_json::from_slice(&raw).map_err(|_| ApiError::backend())?;
        let mut measured = ledger::Usage::default();
        measured.observe(&value, api);
        if dynamo {
            project_response(&mut value, api, family == Family::DeepSeek)
                .map_err(|_| ApiError::backend())?;
        } else if kimi_router_chat {
            crate::protocol::stream::kimi_chat_cache(&mut value);
        }
        if api == Api::Responses {
            crate::protocol::stream::responses_usage(&mut value);
        }
        if let Some(writes) = cache_writes {
            writes.project_chat(&mut value);
        }
        if let Some(adapter) = restore {
            adapter.restore_response(&mut value)?;
        }
        if let Some(session) = &mut reasoning_session {
            session.response(&mut value, true)?;
        }
        if kimi_summary {
            crate::protocol::kimi_summary::response(&mut value);
        }
        if let Some(echo) = response_echo {
            echo.project(&mut value);
        }
        if legacy_functions {
            legacy_chat::restore_response(&mut value)?;
        }
        if kimi_stateless {
            value
                .as_object_mut()
                .ok_or_else(ApiError::backend)?
                .extend(crate::models::kimi::stateless_response_metadata());
        }
        if anonymous_response {
            plain_compat::stateless_metadata(value.as_object_mut().ok_or_else(ApiError::backend)?);
        }
        Ok((value, measured))
    })
    .await?;
    let old_id = obs.usage.up_id.take();
    obs.usage = measured;
    obs.usage.up_id = obs.usage.up_id.take().or(old_id);
    if let Some(turn) = turn.as_ref() {
        turn.project(&mut value)?;
        if !managed_conversation {
            wait(deadline, turn.persist(&value)).await?;
        }
    } else if api == Api::Responses && shim_history {
        value["store"] = json!(false);
        value["previous_response_id"] = Value::Null;
    }
    let moderated_sse = check.is_some() && obs.stream;
    let data = if let Some(check) = check {
        obs.diagnostic.stage = "moderation_output";
        obs.stage("moderation_output");
        let doc = moderation::output(&value)?;
        if wait(deadline, check.blocked(&app, &doc)).await? {
            value = moderation::refusal(grant, Some(value["usage"].take()));
        }
        moderation::encode(&value, obs.stream, include)?
    } else if managed_conversation {
        if !matches!(value["status"].as_str(), Some("completed" | "incomplete")) {
            return Err(ApiError::backend());
        }
        let (data, value) = cpu(&app, move || {
            let data = serde_json::to_vec(&value).map_err(|_| ApiError::backend())?;
            if data.len() > 16 * 1024 * 1024 { return Err(ApiError::backend()); }
            Ok((data, value))
        }).await?;
        wait(deadline, turn.as_ref().ok_or_else(ApiError::backend)?.persist(&value)).await?;
        data
    } else {
        cpu(&app, move || serde_json::to_vec(&value).map_err(|_| ApiError::backend())).await?
    };
    response
        .headers_mut()
        .unwrap()
        .insert("content-type", HeaderValue::from_static(if moderated_sse { "text/event-stream" } else { "application/json" }));
    app.metrics
        .output_bytes
        .fetch_add(data.len() as u64, Ordering::Relaxed);
    obs.outbytes = data.len();
    // Hold the response reservation until Hyper consumes or drops the payload.
    let data = Bytes::from(data);
    let payload = data.clone();
    let stream = async_stream::stream! {let _reservation=reservation;yield Ok::<Bytes,std::io::Error>(payload);};
    let response = response
        .body(Body::from_stream(stream))
        .map_err(|_| ApiError::backend())?;
    if status != StatusCode::OK {
        capture_response(obs.failure.as_mut().map(|(_, r)| r), &response, &data);
    }
    Ok((response, None))
}
async fn read_response(
    up: &mut reqwest::Response,
    request_id: &str,
    limit: usize,
    deadline: Option<Instant>,
    idle: Option<Duration>,
    mut reservation: Option<&mut Reservation>,
) -> Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    while let Some(chunk) = next_chunk(up, request_id, deadline, idle).await? {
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
fn stream_response(
    mut response: Response,
    mut state: StreamState,
    mut obs: Observation,
) -> Response {
    obs.diagnostic.stage = "stream";
    if let Some(tx) = &mut obs.tls_request {
        tx.streaming();
    }
    let http_status = response.status().as_u16();
    obs.http_status = Some(http_status);
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-cache"));
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    if let Some((_, record)) = &mut obs.failure {
        record.response_headers(response.headers());
        record.response_body(&Bytes::new());
        record.upstream_body(&Bytes::new(), false);
    }
    let stream = async_stream::stream! {
        obs.stage("stream");
        let mut first_byte=false;let mut content=false;let mut failure=None;
        loop {
            let chunk=match next_chunk(&mut state.upstream,&obs.id,state.deadline,state.idle).await {Ok(v)=>v,Err(e)=>{failure=Some(e);break}};
            let final_chunk=chunk.is_none();let chunk=chunk.unwrap_or_default();
            if let Some((_, record)) = &mut obs.failure { record.upstream_body(&chunk, false); }
            if !first_byte&&!chunk.is_empty(){first_byte=true;obs.stats.observe(4,obs.start.elapsed());}
            let process=(||->Result<Vec<u8>>{
                let buffered=state.projector.buffered()+state.tools.as_ref().map_or(0,ToolStream::buffered)+state.history.as_ref().map_or(0,history::events::Events::buffered);
                state.reservation.resize((buffered+chunk.len()).saturating_mul(8)+65536)?;
                let data=if let Some(tools)=&mut state.tools{tools.feed(&chunk,final_chunk)?}else{chunk.to_vec()};
                let result=state.projector.feed(&data,final_chunk).map_err(|error|{ obs.diagnostic.reason=Some(json!({"code":"stream_protocol_error","message":error.0})); ApiError::backend() });
                let mut measured = state.projector.accounting.clone();
                measured.up_id = measured.up_id.or_else(|| obs.usage.up_id.clone());
                obs.usage = measured;
                let data = result?;
                let data=if let Some(history)=&mut state.history{history.feed(&data)?}else{data};
                let buffered=state.projector.buffered()+state.tools.as_ref().map_or(0,ToolStream::buffered)+state.history.as_ref().map_or(0,history::events::Events::buffered);
                state.reservation.resize((buffered+data.len()).saturating_mul(8)+65536)?;Ok(data)
            })();
            let data=match process {Ok(v)=>v,Err(e)=>{failure=Some(e);break}};
            if !data.is_empty(){if !content&&state.projector.has_content{content=true;obs.stats.observe(5,obs.start.elapsed());}obs.outbytes += data.len();obs.stats.output_bytes.fetch_add(data.len()as u64,Ordering::Relaxed);let data=Bytes::from(data); if let Some((_,record))=&mut obs.failure {record.response_body(&data);} yield Ok::<Bytes,std::io::Error>(data);}
            if final_chunk{
                if let Some(history)=&mut state.history{match wait(state.deadline,history.finish()).await{Ok(tail)=>{if !tail.is_empty(){obs.outbytes += tail.len();let tail=Bytes::from(tail);if let Some((_,record))=&mut obs.failure {record.response_body(&tail);}yield Ok(tail);}},Err(e)=>failure=Some(e)}}
                break;
            }
            tokio::task::yield_now().await;
        }
        if let Some(error)=failure {
            if obs.diagnostic.reason.is_none(){obs.diagnostic.local(&error);}
            obs.status=error.status;obs.failure_error(&error);obs.complete=true;
            let api = state.projector.api;
            let code = obs.diagnostic.reason.as_ref().and_then(|r| r["code"].as_str()).unwrap_or(&error.code);
            let event = errors::stream_failure(api, code);
            let data = Bytes::from(crate::protocol::stream::encode_event(if api==Api::Chat{""}else{"error"}, &event));
            if let Some((_,record))=&mut obs.failure {record.response_body(&data);}yield Ok(data);
        }else if state.projector.failed {
            obs.diagnostic.reason=state.projector.failure_reason.take();
            obs.status=502;obs.stage("upstream_sse_error");obs.failure_error(&ApiError::backend());
        }else{obs.status=http_status;}
        obs.complete=true;
        drop(obs);
    };
    *response.body_mut() = Body::from_stream(stream);
    response
}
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
