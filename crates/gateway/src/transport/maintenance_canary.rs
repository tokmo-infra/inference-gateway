//! Explicit private TLS endpoint for a single stateless Chat cohort.
use super::{App, handle, ingress, listener};
use crate::error::{ApiError, invalid};
use axum::{
    Extension, Router,
    extract::{ConnectInfo, Request, State},
    http::{StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::Value;
use std::{net::{IpAddr, Ipv4Addr}, sync::Arc};

pub(super) const BODY_CAP: usize = 256 * 1024;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Canary {
    pub address: Ipv4Addr,
    pub source: Ipv4Addr,
    pub model: String,
    pub caller: String,
    pub binding_profile: String,
    pub binding_version: String,
    pub binding_namespace: String,
}

impl Canary {
    pub fn valid_labels(&self) -> bool {
        [&self.model, &self.caller, &self.binding_profile, &self.binding_version, &self.binding_namespace]
            .into_iter()
            .all(|s| !s.is_empty() && s.len() <= 96 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)))
    }

    pub(super) fn allowed_caller(&self, caller: Option<&ingress::VerifiedCaller>) -> bool {
        caller.is_some_and(|c| c.auth == "key" && !c.ephemeral() && c.name() == self.caller && !c.legacy_binding_cache())
    }

    pub(super) fn check(&self, body: &mut Value, uri: &Uri) -> Result<(), ApiError> {
        let valid = uri.query().is_none()
            && body["model"].as_str() == Some(self.model.as_str())
            && body.as_object().is_some_and(|m| m.keys().all(|k| matches!(k.as_str(),
                "model" | "messages" | "stream" | "max_tokens" | "store")))
            && body.get("store").is_none_or(|v| v == false)
            && body.get("stream").is_none_or(Value::is_boolean)
            && body["max_tokens"].as_u64().is_some_and(|n| (1..=1024).contains(&n))
            && body["messages"].as_array().is_some_and(|v| {
                !v.is_empty() && v.len() <= 64 && v.iter().all(|m| {
                    m.as_object().is_some_and(|o| o.len() == 2)
                        && matches!(m["role"].as_str(), Some("system" | "user" | "assistant"))
                        && m["content"].as_str().is_some_and(|s| !s.is_empty())
                })
            });
        if !valid {
            return invalid(
                "",
                "Maintenance canary accepts bounded text-only Chat with no stored state.",
            );
        }
        // No backend storage. Request feature fields cannot select a different route.
        body["store"] = Value::Bool(false);
        Ok(())
    }
}

async fn verified_source(
    State(canary): State<Canary>,
    ConnectInfo(listener::Peer(peer)): ConnectInfo<listener::Peer>,
    request: Request,
    next: Next,
) -> Response {
    if peer.ip() != IpAddr::V4(canary.source) {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(request).await
}

pub fn router(app: Arc<App>, canary: Canary) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(handle))
        .layer(Extension(ingress::Listener::Tls))
        .layer(Extension(canary.clone()))
        .layer(middleware::from_fn_with_state(canary, verified_source))
        .with_state(app)
}
