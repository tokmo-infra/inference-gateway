//! Source grants admit a request, never a channel. History references (including
//! input item references) return the same 404 before any store, worker or model
//! access. Explicit persistence/background work returns 400. Full replay with
//! inline tool calls/results is valid even when the items carry their original IDs.
use crate::{
    config::{Binding, Target},
    error::ApiError,
    history,
    protocol::Api,
};
use serde_json::{Map, Value, json};

/// This is a query on an already authorized, fixed POST endpoint. Inspect
/// decoded names only for policy checks; never rebuild the forwarded query.
pub(super) fn inference_target(uri: &http::Uri) -> Result<&str, ApiError> {
    let Some(target) = uri.path_and_query() else {
        return Ok(uri.path());
    };
    let Some(query) = target.query() else {
        return Ok(uri.path());
    };
    validate_query_names(query, 0)?;
    Ok(target.as_str())
}

fn validate_query_names(query: &str, depth: usize) -> Result<(), ApiError> {
    let invalid = || {
        ApiError::invalid(
            "query",
            "This query conflicts with private ingress controls.",
        )
    };
    for part in query.split(['&', ';']) {
        let Some((key, value)) = url::form_urlencoded::parse(part.as_bytes()).next() else {
            continue;
        };
        let root = key
            .split(['[', '.', '\0', '=', '&', ';'])
            .next()
            .unwrap_or_default();
        let name = root.to_ascii_lowercase().replace('-', "_");
        if matches!(
            name.as_str(),
            "previous_response_id" | "previous_input_messages" | "conversation"
        ) {
            return Err(history::missing());
        }
        if depth == 0
            && matches!(name.as_str(), "store" | "background")
            && root == key
            && value == "false"
        {
            continue;
        }
        if reserved_query_key(&name) {
            return Err(invalid());
        }
        // Different form parsers can expose another name after decoding. Only
        // inspect that name, never fields embedded in an ordinary query value.
        if key.contains(['&', ';', '='])
            || key
                .as_bytes()
                .windows(3)
                .any(|w| w[0] == b'%' && w[1..].iter().all(u8::is_ascii_hexdigit))
        {
            if depth == 2 {
                return Err(invalid());
            }
            validate_query_names(&key, depth + 1)?;
        }
    }
    Ok(())
}

fn reserved_query_key(name: &str) -> bool {
    matches!(
        name,
        // Stateless history and backend session controls.
        "store" | "background" | "prompt" | "session_id" | "session_params" | "session_control"
        | "parent_session_id" | "agent_id" | "agent_session_id" | "agent_session" | "agent_hint"
        | "agent_context" | "kv_transfer_params" | "vllm_xargs" | "nvext"
        // Registry, target binding, and cache scope are chosen by ingress.
        | "model" | "deployment" | "model_routes" | "default_route" | "upstream" | "upstream_url"
        | "base_url" | "routing_key" | "cache_salt" | "prompt_cache_key" | "prompt_cache_retention"
        // No alternate credentials, trusted peer, or tenant through the query.
        | "authorization" | "proxy_authorization" | "api_key" | "x_api_key" | "access_token" | "cookie"
        | "tenant_id" | "x_tenant_id" | "forwarded" | "x_forwarded_for" | "x_real_ip" | "x_session_id"
        | "thread_id" | "x_parent_session_id" | "x_claude_code_session_id" | "x_codex_parent_thread_id"
    ) || [
        "x_shim_",
        "x_dynamo_",
        "x_media_",
        "x_tokmo_caller_",
        "x_tokmo_billing_",
    ]
    .iter()
    .any(|p| name.starts_with(p))
}

/// Return true only for a legacy Chat no-op that we converted into an explicit
/// non-storage request. Caller must still run the stateless control checks.
/// See docs/chat-store-compat.md before adding a backend or version here.
pub(super) fn normalize_chat_store(body: &mut Value, model: &str, binding: &Binding) -> bool {
    let Some(store @ (Value::Bool(true) | Value::Null)) = body.get_mut("store") else {
        return false;
    };
    let reviewed = matches!(
        (
            model,
            binding.target,
            binding.profile.as_str(),
            binding.version.as_str()
        ),
        (
            "deepseek-v4.1-flash-1017",
            Target::Dynamo,
            "performance-default-v1",
            "20261205-t01"
        ) | (
            "deepseek-v4.1-flash-1214",
            Target::Dynamo,
            "performance-default-v1",
            "20261214-t01"
        ) | (
            "kimi-k3.1-pro",
            Target::Router,
            "official-first-v1",
            "621b730-72c0214"
        ) | (
            "glm-5.3-flash",
            Target::Legacy,
            "official-first-v1",
            "72c0214"
        )
    );
    if reviewed {
        *store = Value::Bool(false);
    }
    reviewed
}

/// Prefix sharing never opts in to resuming a backend session or importing someone else's KV.
/// Drop backend-only control envelopes before any worker or model sees the request.
pub(super) fn cache_only_input(body: &mut Value, api: Api) -> Result<(), ApiError> {
    let obj = body.as_object_mut().expect("validated request object");
    if api != Api::Responses {
        if [
            "previous_response_id",
            "conversation",
            "previous_input_messages",
        ]
        .iter()
        .any(|k| obj.get(*k).is_some_and(|v| !v.is_null()))
        {
            return Err(history::missing());
        }
        for field in ["store", "background"] {
            if obj.get(field).is_some_and(|v| v != false) {
                return Err(ApiError::invalid(
                    field,
                    "Only stateless requests are allowed for this source.",
                ));
            }
        }
    }
    for field in [
        "session_control",
        "kv_transfer_params",
        "agent_context",
        "agent_hint",
    ] {
        obj.remove(field);
    }
    if let Some(extra) = obj.get_mut("vllm_xargs").and_then(Value::as_object_mut) {
        for field in [
            "session_id",
            "session_params",
            "session_control",
            "kv_transfer_params",
            "agent_context",
            "agent_hint",
        ] {
            extra.remove(field);
        }
    }
    Ok(())
}

pub(super) fn reject_backend_references(input: &Value) -> Result<(), ApiError> {
    fn reference(item: &Value) -> bool {
        item["type"] == "item_reference"
            || (!item["id"].is_null()
                && !(item["type"] == "tool_search_output" && item["tools"].is_array())
                && !(item["type"] == "computer_call"
                    && item["actions"].as_array().is_some_and(|xs| !xs.is_empty()))
                && ![
                    "content",
                    "arguments",
                    "output",
                    "input",
                    "summary",
                    "encrypted_content",
                    "action",
                    "text",
                    "image_url",
                    "results",
                    "result",
                    "code",
                ]
                .iter()
                .any(|k| {
                    item.get(*k).is_some_and(|v| match (*k, v) {
                        (_, Value::Null) => false,
                        // An empty inline tool result is complete; empty message
                        // content or summary alone cannot resolve an item ID.
                        ("content" | "summary" | "text" | "encrypted_content", Value::Array(a)) => {
                            !a.is_empty()
                        }
                        (
                            "content" | "summary" | "text" | "encrypted_content",
                            Value::String(s),
                        ) => !s.is_empty(),
                        _ => true,
                    })
                }))
    }
    if reference(input)
        || input.as_array().is_some_and(|items| {
            items.iter().any(|item| {
                reference(item)
                    || item["content"]
                        .as_array()
                        .is_some_and(|parts| parts.iter().any(reference))
            })
        })
    {
        return Err(history::missing());
    }
    Ok(())
}

pub(super) fn stateless_input(body: &mut Value) -> Result<(), ApiError> {
    responses_input(body, false)
}
pub(super) fn responses_input(body: &mut Value, local_history: bool) -> Result<(), ApiError> {
    let obj = body.as_object_mut().expect("validated request object");
    for key in [
        "previous_response_id",
        "conversation",
        "previous_input_messages",
    ] {
        if local_history && key == "previous_response_id" {
            continue;
        }
        if obj.remove(key).is_some_and(|v| !v.is_null()) {
            return Err(history::missing());
        }
    }
    let input = obj.get("input").unwrap_or(&Value::Null);
    reject_backend_references(input)?;
    for key in ["store", "background"] {
        if local_history && key == "store" {
            continue;
        }
        if obj.get(key).is_some_and(|v| v != false) {
            return Err(ApiError::invalid(
                key,
                "Only stateless Responses are allowed for this source.",
            ));
        }
    }
    if !(input.as_str().is_some_and(|s| !s.is_empty())
        || input.as_array().is_some_and(|a| !a.is_empty()))
    {
        return Err(ApiError::invalid(
            "input",
            "Send the full conversation in input.",
        ));
    }
    if obj.get("prompt").is_some_and(|v| !v.is_null()) {
        return Err(ApiError::invalid(
            "prompt",
            "Send inline input rather than a stored prompt.",
        ));
    }
    if !local_history {
        obj.insert("store".into(), json!(false));
    }
    Ok(())
}

// Run after model/tool preparation, immediately before routing/serialization.
// Keep the old prompt-cache hint only for policies that opt into shared prefix caching.
// Stateful backend session fields are removed in either mode.
pub(super) fn finish_wire(
    body: &mut Value,
    api: Api,
    target: Target,
    private_prompt_key: Option<&str>,
) {
    let obj = body.as_object_mut().expect("prepared request object");
    for key in [
        "session_id",
        "parent_session_id",
        "agent_id",
        "agent_session_id",
        "agent_session",
        "session_params",
        "routing_key",
        "prompt_cache_retention",
    ] {
        obj.remove(key);
    }
    if target != Target::Dynamo {
        obj.remove("nvext");
    }
    if let (Some(key), Some(private)) = (obj.get_mut("prompt_cache_key"), private_prompt_key) {
        *key = json!(private);
    }
    if api == Api::Responses {
        obj.insert("store".into(), json!(false));
    }
}

pub(super) fn stateless_metadata(obj: &mut Map<String, Value>) {
    obj.insert("store".into(), json!(false));
    obj.insert("previous_response_id".into(), Value::Null);
    obj.insert("background".into(), json!(false));
    obj.insert("conversation".into(), Value::Null);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chat_store_exception_requires_a_reviewed_contract() {
        let binding: Binding = serde_json::from_value(json!({
            "target":"legacy", "profile":"official-first-v1", "version":"72c0214",
            "namespace":"test", "endpoints":["chat/completions"]
        }))
        .unwrap();
        for (model, target, profile, version, allow) in [
            (
                "glm-5.3-flash",
                Target::Legacy,
                "official-first-v1",
                "72c0214",
                true,
            ),
            (
                "glm-5.3",
                Target::Legacy,
                "official-first-v1",
                "72c0214",
                false,
            ),
            (
                "glm-5.3-flash",
                Target::Router,
                "official-first-v1",
                "72c0214",
                false,
            ),
            ("glm-5.3-flash", Target::Legacy, "other", "72c0214", false),
            (
                "glm-5.3-flash",
                Target::Legacy,
                "official-first-v1",
                "next",
                false,
            ),
        ] {
            let variant = Binding {
                target,
                profile: profile.into(),
                version: version.into(),
                ..binding.clone()
            };
            for mut body in [
                json!({}),
                json!({"store":false}),
                json!({"store":true}),
                json!({"store":null}),
                json!({"store":"true"}),
            ] {
                let original = body.clone();
                let normalize =
                    allow && matches!(body.get("store"), Some(Value::Null | Value::Bool(true)));
                assert_eq!(normalize_chat_store(&mut body, model, &variant), normalize);
                assert_eq!(
                    body,
                    if normalize {
                        json!({"store":false})
                    } else {
                        original
                    }
                );
            }
        }
    }

    #[test]
    fn prefix_compat_accepts_complete_replay_and_keeps_only_cache_fields() {
        let input = json!([{"type":"function_call_output","call_id":"c1","output":"complete"}]);
        for cache_salt in [None, Some("subpartition")] {
            let mut body = json!({"input":input,"prompt_cache_key":"hint","session_id":"untrusted","session_params":{"session_id":"untrusted"},"session_control":{"action":"open"},"kv_transfer_params":{"transfer_id":"untrusted"},"vllm_xargs":{"agent_hint":{"session_id":"untrusted"},"other":1}});
            if let Some(salt) = cache_salt {
                body["cache_salt"] = json!(salt);
            }
            cache_only_input(&mut body, Api::Responses).unwrap();
            stateless_input(&mut body).unwrap();
            finish_wire(&mut body, Api::Responses, Target::Legacy, None);
            assert_eq!(body["input"], input);
            assert_eq!(body["prompt_cache_key"], "hint");
            assert_eq!(body.get("cache_salt").and_then(Value::as_str), cache_salt);
            assert_eq!(body["store"], false);
            assert_eq!(body["vllm_xargs"], json!({"other":1}));
            assert!(!body.to_string().contains("untrusted"));
        }
        for api in [Api::Chat, Api::Messages] {
            assert_eq!(
                cache_only_input(&mut json!({"previous_response_id":"old"}), api)
                    .unwrap_err()
                    .status,
                404
            );
            assert_eq!(
                cache_only_input(&mut json!({"store":true}), api)
                    .unwrap_err()
                    .status,
                400
            );
        }
    }
}
