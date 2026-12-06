//! Source grants admit a request, never a channel. History references (including
//! input item references) return the same 404 before any store, worker or model
//! access. Explicit persistence/background work returns 400. Full replay with
//! inline tool calls/results is valid even when the items carry their original IDs.
use crate::{config::Target, error::ApiError, history, protocol::Api};
use serde_json::{Map, Value, json};

pub(super) fn stateless_input(body: &mut Value) -> Result<(), ApiError> {
    let obj = body.as_object_mut().expect("validated request object");
    for key in [
        "previous_response_id",
        "conversation",
        "previous_input_messages",
    ] {
        if obj.remove(key).is_some_and(|v| !v.is_null()) {
            return Err(history::missing());
        }
    }
    fn reference(item: &Value) -> bool {
        item["type"] == "item_reference"
            || (!item["id"].is_null()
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
    let input = obj.get("input").unwrap_or(&Value::Null);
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
    for key in ["store", "background"] {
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
    obj.insert("store".into(), json!(false));
    Ok(())
}

// Run after model/tool preparation, immediately before routing/serialization.
// bind/prepare already use the ephemeral tenant for Dynamo headers, media jobs
// and Router/native cache salts. Discard alternate client routing hints too.
pub(super) fn finish_wire(body: &mut Value, api: Api, target: Target, tenant: &str) {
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
    if let Some(key) = obj.get_mut("prompt_cache_key") {
        *key = json!(tenant);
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
