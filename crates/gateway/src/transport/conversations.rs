//! Verified caller Conversations API. Both endpoints are local to the gateway.
//!
//! Tokmo v1 control routes: TLS, a dedicated registered key, JSON metadata,
//! and the same strict-local history authority used by every gateway slot.

use super::{
    App, Result, body_too_large, budget, content_length, cpu, error_response, header, ingress,
    listener, read_request, tls_callers, wait,
};
use crate::{backends, error::ApiError, history, protocol::Api};
use axum::{
    Extension, Router,
    body::Bytes,
    extract::{ConnectInfo, Request, State},
    response::{IntoResponse, Response},
    routing::any,
};
use http::{HeaderValue, Method, StatusCode};
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Arc, sync::atomic::Ordering, time::Duration};
use tokio::time::Instant;

pub(super) const COLLECTION_PATH: &str = "/v1/conversations";
pub(super) const ITEM_PATH: &str = "/v1/conversations/{id}";
pub(super) const ID_PREFIX: &str = "/v1/conversations/";
const MAX_BODY: usize = 32 * 1024;
pub(super) const MAX_TURN_BODY: usize = 4 * 1024 * 1024;




pub(super) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route(COLLECTION_PATH, any(hidden).post(handle))
        .route(ITEM_PATH, any(hidden).get(handle).head(hidden))
}

fn path_denied() -> ApiError {
    ApiError {
        status: 404,
        code: "path_not_allowed".into(),
        message: "Path is not allowed.".into(),
        param: None,
    }
}

async fn hidden() -> StatusCode {
    StatusCode::NOT_FOUND
}

pub(super) fn owner(
    app: &App,
    caller: &ingress::VerifiedCaller,
    cluster: &history::Cluster,
) -> Result<String> {
    if caller.listener != ingress::Listener::Tls || caller.auth != "key" || caller.ephemeral()
        || caller.legacy_binding_cache() || caller.history_channel().is_some() || !caller.path_allowed(COLLECTION_PATH) {
        return Err(path_denied());
    }
    let partition = backends::opaque_id(
        &app.key,
        "conversation-owner/v1",
        &[&app.tenant, caller.name()],
    );
    Ok(cluster.contract_scope(&partition))
}

async fn handle(
    State(app): State<Arc<App>>,
    ConnectInfo(listener::Peer(source)): ConnectInfo<listener::Peer>,
    Extension(listener): Extension<ingress::Listener>,
    request: Request,
) -> Response {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let mut response = match wait(Some(Instant::now() + Duration::from_secs(10)), execute(&app, source, listener, request)).await {
        Ok(data) => {
            app.metrics
                .output_bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            (
                [
                    ("content-type", HeaderValue::from_static("application/json")),
                    ("x-request-id", header(&id)),
                    ("x-tokmo-request-id", header(&id)),
                    ("server", HeaderValue::from_static("tokmo")),
                ],
                data,
            )
                .into_response()
        }
        Err(error) => error_response(error, Api::Responses, &id, None),
    };
    response.headers_mut().insert(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

async fn execute(
    app: &App,
    source: SocketAddr,
    listener: ingress::Listener,
    request: Request,
) -> Result<Bytes> {
    let start = Instant::now();
    let caller = super::authorized(app, &request, source, listener)
        .map_err(|_| path_denied())?
        .ok_or_else(path_denied)?;
    if caller.auth != "key" || caller.ephemeral() {
        if let Some(monitor) = app.caller_metrics(listener) {
            monitor.reject(caller.name(), "path_not_allowed");
        }
        return Err(path_denied());
    }
    if request.uri().query().is_some() {
        return Err(ApiError::invalid("", "Query parameters are not supported."));
    }
    let cluster = app.history.as_ref().filter(|c| c.supports_conversations()).ok_or_else(history::unavailable)?;
    let owner = owner(app, &caller, cluster)?;
    let retry = if request.method() == Method::POST {
        if !request.headers().get(http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(';').next().is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))) {
            return Err(ApiError::invalid("", "Expected application/json."));
        }
        history::conversation_retry::tokmo_key(request.headers(), false)?
    } else {
        if request.headers().contains_key("idempotency-key") { return Err(ApiError::invalid("Idempotency-Key", "GET does not accept an Idempotency-Key.")); }
        None
    };
    let conversation_id = if request.method() == Method::GET {
        let id = request
            .uri()
            .path()
            .strip_prefix(ID_PREFIX)
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
            .ok_or_else(|| ApiError {
                status: 404,
                code: "conversation_not_found".into(),
                message: "Conversation not found.".into(),
                param: None,
            })?;
        Some(id.to_owned())
    } else {
        None
    };
    let cap = if conversation_id.is_some() {
        0
    } else {
        MAX_BODY
            .min(caller.body_limit())
            .min(caller.non_media_body_limit())
    };
    let declared = content_length(request.headers());
    let monitor = app.caller_metrics(listener);
    let mut stage = "admission";
    let mut tx = None;
    let result = async {
        if declared.is_some_and(|n| n > cap as u64 || monitor.is_some_and(|m| m.too_large(n))) {
            return Err(body_too_large());
        }
        let _pending = caller.pending()?;
        let _inflight = app.inflight.try_admit().ok_or_else(|| {
            app.metrics.rejected.fetch_add(1, Ordering::Relaxed);
            budget::overloaded()
        })?;
        tx = monitor.map(|m| m.admit(caller.name()));
        if let (Some(tx), Some(n)) = (&mut tx, declared) {
            tx.read_bytes(n as usize)?;
        }
        stage = "request_read";
        let mut reservation = app.body_budget.reservation();
        let mut raw = Vec::new();
        let upload_seconds = if listener == ingress::Listener::Tls {
            300
        } else {
            900
        };
        wait(
            Some(start + Duration::from_secs(upload_seconds)),
            read_request(
                request.into_body(),
                &mut reservation,
                cap,
                &mut raw,
                tx.as_mut(),
            ),
        )
        .await?;
        app.metrics
            .input_bytes
            .fetch_add(raw.len() as u64, Ordering::Relaxed);
        stage = "caller_admission";
        let _running = caller
            .run(|| {
                if let Some(tx) = &mut tx {
                    tx.queued();
                }
            })
            .await?;
        if let Some(tx) = &mut tx {
            tx.running();
        }
        // Reserve for the returned metadata before any storage operation. The
        // JSON buffer keeps its charge until Hyper releases its last reference.
        let mut output = app.stream_budget.reservation();
        output.resize(3 * MAX_BODY)?;
        let value = match conversation_id {
            Some(id) => {
                stage = "storage";
                cluster.get_conversation(&id, &owner).await?
            }
            None => {
                // Even rejected JSON can contain many small heap-backed values.
                reservation.resize(raw.len() * 32 + MAX_BODY)?;
                stage = "request_validation";
                let (metadata, _reservation) = cpu(app, move || {
                    let metadata = validate(&raw)?;
                    Ok((metadata, reservation))
                })
                .await?;
                stage = "storage";

                cluster.create_keyed_conversation(&owner, metadata, retry).await?
            }
        };
        budget::serialize_request(value, output)
    }
    .await;
    if let (Err(error), Some(m)) = (&result, monitor) {
        let reason = tls_callers::reason(error, stage);
        if let Some(tx) = &tx {
            tx.finish(
                "-",
                "conversations",
                error.status,
                true,
                Some(reason),
                &Default::default(),
            );
        } else {
            m.reject(caller.name(), reason);
        }
    }
    result
}

fn validate(raw: &[u8]) -> Result<Value> {
    let mut request: Value = serde_json::from_slice(raw)
        .map_err(|_| ApiError::invalid("", "Invalid JSON request body."))?;
    let request = request.as_object_mut().ok_or_else(|| ApiError::invalid("", "Expected a JSON object."))?;
    if request.keys().any(|field| field != "metadata") {
        return Err(ApiError::invalid("", "Only metadata is supported when creating a conversation."));
    }
    let metadata = request.remove("metadata").unwrap_or_else(|| json!({}));
    if !metadata.as_object().is_some_and(|map| {
        map.len() <= 16
            && map.iter().all(|(key, value)| {
                !key.is_empty()
                    && key.chars().count() <= 64
                    && value
                        .as_str()
                        .is_some_and(|value| value.chars().count() <= 512)
            })
    }) {
        return Err(ApiError::invalid(
            "metadata",
            "Expected at most 16 string pairs with keys of 1–64 characters and values of at most 512 characters.",
        ));
    }
    Ok(metadata)
}

pub(super) fn validate_turn(body: &mut Value, len: usize) -> Result<()> {
    if len > MAX_TURN_BODY { return Err(body_too_large()); }
    let obj = body.as_object_mut().ok_or_else(|| ApiError::invalid("", "Expected a JSON object."))?;
    if let Some(key) = obj.keys().find(|k| !matches!(k.as_str(),
        "model" | "input" | "conversation" | "instructions" | "stream" | "max_output_tokens"
        | "temperature" | "top_p" | "reasoning" | "metadata")) {
        return Err(ApiError::invalid(key.as_str(), "This option is not supported with conversation."));
    }
    if obj.get("stream").is_some_and(|v| !v.is_boolean()) {
        return Err(ApiError::invalid("stream", "Expected a boolean."));
    }
    if obj.get("reasoning").is_some_and(|v| !v.as_object().is_some_and(|options|
        options.iter().all(|(k,v)| matches!(k.as_str(), "effort" | "summary" | "generate_summary")
            && (v.is_string() || v.is_null())))) {
        return Err(ApiError::invalid("reasoning", "Expected supported reasoning options."));
    }
    let invalid = || ApiError::invalid("input", "Expected inline text or an array of inline text messages.");
    match obj.get_mut("input") {
        Some(Value::String(text)) if !text.is_empty() => (),
        Some(Value::Array(items)) if !items.is_empty() => {
            for item in items {
                let Some(item) = item.as_object_mut() else { return Err(invalid()); };
                if item.keys().any(|k| !matches!(k.as_str(), "type" | "role" | "content"))
                    || item.get("type").is_some_and(|v| v != "message") {
                    return Err(invalid());
                }
                let assistant = match item.get("role").and_then(Value::as_str) {
                    Some("assistant") => true,
                    Some("system" | "user" | "developer") => false,
                    _ => return Err(invalid()),
                };
                match item.get_mut("content") {
                    Some(Value::String(text)) if !text.is_empty() => (),
                    Some(Value::Array(parts)) if !parts.is_empty() => {
                        for part in parts {
                            if !part.as_object().is_some_and(|o| o.len() == 2)
                                || part["type"] != "input_text"
                                || !part["text"].as_str().is_some_and(|s| !s.is_empty()) {
                                return Err(invalid());
                            }
                            if assistant { part["type"] = json!("output_text"); }
                        }
                    }
                    _ => return Err(invalid()),
                }
            }
        }
        _ => return Err(invalid()),
    }
    Ok(())
}
