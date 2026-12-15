//! Backend metadata is derived only from validated configuration and identity.
mod protocol_options;
pub mod prepare;
pub mod sampling;
use crate::{
    config::{Binding, Target},
    error::ApiError,
};
use hmac::{Hmac, Mac};
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::json;
use sha2::Sha256;

pub fn opaque_id(key: &[u8], purpose: &str, parts: &[&str]) -> String {
    let tuple: Vec<&str> = ["shim-binding/v1", purpose]
        .into_iter()
        .chain(parts.iter().copied())
        .collect();
    let message = serde_json::to_vec(&tuple).expect("string tuple serializes");
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts a key of any size");
    mac.update(&message);
    format!("v1.{}", hex::encode(mac.finalize().into_bytes()))
}

fn normalized(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

pub fn logical_session_key(
    headers: &HeaderMap,
    configured: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let Some(configured) = configured else {
        return Ok(None);
    };
    let name = configured.to_ascii_lowercase();
    if !matches!(
        name.as_str(),
        "x-session-id" | "thread-id" | "x-claude-code-session-id"
    ) {
        return Err(ApiError::backend());
    }
    if headers
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| normalized(v.trim()) == name)
    {
        return Ok(None);
    }
    let values: Vec<_> = headers
        .iter()
        .filter(|(k, _)| normalized(k.as_str()) == name)
        .collect();
    if values.is_empty() {
        return Ok(None);
    }
    if values.len() != 1 || values[0].0.as_str() != name {
        return Err(ApiError::invalid("", "Ambiguous session affinity header."));
    }
    let value = std::str::from_utf8(values[0].1.as_bytes())
        .map_err(|_| ApiError::invalid("", "Invalid session affinity header."))?;
    if value.is_empty()
        || value.trim() != value
        || value.len() > 1024
        || value.chars().any(|c| c < ' ' || c == '\u{7f}')
    {
        return Err(ApiError::invalid("", "Invalid session affinity header."));
    }
    Ok(Some(serde_json::to_string(&json!([name, value])).unwrap()))
}

/// Old binding material is available only to backend prefix-cache routing.
pub struct LegacyBindingCache {
    tenant: String,
    key: Vec<u8>,
}
impl LegacyBindingCache {
    pub fn new(tenant: String, key: Vec<u8>) -> Result<Self, &'static str> {
        if tenant.trim().is_empty() || !(32..=4096).contains(&key.len()) {
            return Err("invalid legacy cache binding inputs");
        }
        Ok(Self { tenant, key })
    }
    pub fn supports(model: &str, target: Target) -> bool {
        matches!(
            (model, target),
            ("deepseek-v4.1-flash-1017" | "deepseek-v4.1-flash-1214", Target::Dynamo)
                | ("kimi-k3.1-pro", Target::Router)
                | ("glm-5.3" | "glm-5.3-flash", Target::Legacy)
        )
    }
}
#[derive(Clone, Copy)]
pub struct BindingScope<'a> {
    pub tenant: &'a str,
    pub key: &'a [u8],
    pub legacy_cache: Option<&'a LegacyBindingCache>,
    /// Available to registered callers; never replaces the identity used for history or sessions.
    pub deployment_cache_tenant: Option<&'a str>,
}
impl<'a> BindingScope<'a> {
    pub fn new(tenant: &'a str, key: &'a [u8]) -> Self {
        Self {
            tenant,
            key,
            legacy_cache: None,
            deployment_cache_tenant: None,
        }
    }
    fn legacy_or_active(&self) -> (&str, &[u8]) {
        self.legacy_cache
            .map_or((self.tenant, self.key), |c| (&c.tenant, &c.key))
    }
}
pub struct Bound {
    pub headers: HeaderMap,
    pub session: Option<String>,
    pub scope: String,
}

pub fn bind(
    binding: &Binding,
    model: &str,
    tenant: &str,
    key: &[u8],
    request_id: &str,
    client: &HeaderMap,
) -> Result<Bound, ApiError> {
    bind_scoped(
        binding,
        model,
        BindingScope::new(tenant, key),
        request_id,
        client,
    )
}

pub fn bind_scoped(
    binding: &Binding,
    model: &str,
    scope: BindingScope<'_>,
    request_id: &str,
    client: &HeaderMap,
) -> Result<Bound, ApiError> {
    if scope.tenant.trim().is_empty() || !(32..=4096).contains(&scope.key.len()) {
        return Err(ApiError::backend());
    }
    let nominated: Vec<_> = client
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|v| v.trim().to_ascii_lowercase())
        .collect();
    let mut headers = HeaderMap::new();
    for (name, value) in client {
        let reserved = normalized(name.as_str());
        if matches!(
            reserved.as_str(),
            "host"
                | "connection"
                | "keep-alive"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailer"
                | "trailers"
                | "transfer-encoding"
                | "upgrade"
                | "content-length"
                | "content-type"
                | "authorization"
                | "x-api-key"
                | "cookie"
                | "x-forwarded-for"
                | "forwarded"
                | "x-real-ip"
                | "x-tokmo-caller-key"
                | "x-tokmo-request-id"
                | "accept-encoding"
                | "x-tenant-id"
                | "x-request-id"
                | "x-claude-code-session-id"
                | "x-claude-code-agent-id"
                | "x-claude-code-parent-agent-id"
                | "thread-id"
                | "x-codex-parent-thread-id"
                | "x-session-id"
                | "x-parent-session-id"
        ) || reserved.starts_with("x-dynamo-")
            || reserved.starts_with("x-media-")
            || reserved.starts_with("x-shim-")
            || reserved.starts_with("x-tokmo-caller-")
            || reserved.starts_with("x-tokmo-billing-")
            || nominated.iter().any(|n| n == name.as_str())
        {
            continue;
        }
        headers.append(name.clone(), value.clone());
    }
    headers.insert("accept-encoding", HeaderValue::from_static("identity"));
    headers.insert(
        "x-request-id",
        HeaderValue::from_str(request_id).map_err(|_| ApiError::backend())?,
    );
    let mut session = None;
    if binding.target == Target::Dynamo {
        // Only this header selects the prefix partition on the reviewed Dynamo contract.
        // Isolation overrides even an explicit legacy cache grant for the prefix alone.
        let (prefix_tenant, prefix_key) = if binding.isolate_prefix_cache_per_caller {
            (scope.tenant, scope.key)
        } else if scope.legacy_cache.is_some() || binding.history_owner(model) == "backend" {
            scope.legacy_or_active()
        } else {
            (scope.deployment_cache_tenant.unwrap_or(scope.tenant), scope.key)
        };
        let cache = opaque_id(prefix_key, "cache-namespace", &[prefix_tenant, &binding.namespace]);
        headers.insert("x-tenant-id", HeaderValue::from_str(&cache).unwrap());
        if let Some(logical) = logical_session_key(
            client,
            binding.session_affinity_header.as_deref().filter(|name| {
                scope.legacy_cache.is_none() || name.eq_ignore_ascii_case("x-session-id")
            }),
        )? {
            let (tenant, key) = scope.legacy_or_active();
            let value = opaque_id(key, "session", &[tenant, &binding.namespace, &logical]);
            headers.insert(
                "x-dynamo-session-id",
                HeaderValue::from_str(&value).unwrap(),
            );
            session = Some(value);
        }
    }
    if let Some(name) = &binding.upstream_api_key_env {
        let token = std::env::var(name).map_err(|_| ApiError::backend())?;
        if token.is_empty() {
            return Err(ApiError::backend());
        }
        headers.insert(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| ApiError::backend())?,
        );
    }
    let scope = opaque_id(
        scope.key,
        "response-history",
        &[
            scope.tenant,
            &binding.namespace,
            &binding.profile,
            &binding.version,
            binding.id.as_deref().unwrap_or(model),
        ],
    );
    Ok(Bound {
        headers,
        session,
        scope,
    })
}
