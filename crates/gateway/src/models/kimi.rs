//! K31 rules are selected by model profile, independent of backend transport.
use crate::{error::ApiError, protocol::Api};
use serde_json::{Value, json};

// 100 MiB of source video encodes to 139,810,136 Base64 bytes. Leave room
// for JSON framing, text and history without changing other model limits.
pub const MAX_BODY_BYTES: usize = 150_000_000;
pub const MAX_VIDEO_BYTES: usize = 100 * 1024 * 1024;
pub const IDLE_TIMEOUT_SECONDS: u64 = 900;
const EFFORTS: &[&str] = &["none", "low", "high", "max"];

/// Public Responses metadata for the explicitly stateless Kimi binding.
/// Backend defaults (notably tool_choice=none without tools) are execution
/// details. Do not apply this to a binding with an explicit history owner.
pub fn stateless_response_metadata() -> serde_json::Map<String, Value> {
    json!({
        "tool_choice": "auto",
        "store": false,
        "background": false,
        "previous_response_id": null,
        "conversation": null
    })
    .as_object()
    .unwrap()
    .clone()
}

pub fn apply(
    body: &mut Value,
    api: Api,
    stream_usage: Option<bool>,
) -> Result<Vec<String>, ApiError> {
    let allowed_tools = api == Api::Chat && normalize_allowed_tools(body)?;
    let partial = api == Api::Chat && super::kimi_partial::normalize(body)?;
    let obj = body
        .as_object_mut()
        .ok_or_else(|| ApiError::invalid("", "Request body must be an object."))?;
    let mut rewrites = Vec::new();
    if partial {
        rewrites.push("partial->continue_final_message".into());
    }
    if allowed_tools {
        rewrites.push("tool_choice:allowed_tools->subset".into());
    }
    if obj.get("stream").is_some_and(|v| !v.is_boolean()) {
        return Err(ApiError::invalid("stream", "Expected a boolean."));
    }
    let stop_key = match api {
        Api::Chat => Some("stop"),
        Api::Messages => Some("stop_sequences"),
        _ => None,
    };
    if let Some(key) = stop_key {
        if let Some(value) = obj.get(key).filter(|v| !(api == Api::Chat && v.is_null())) {
            let values = if api == Api::Chat && value.is_string() {
                std::slice::from_ref(value)
            } else {
                value
                    .as_array()
                    .map(Vec::as_slice)
                    .ok_or_else(|| ApiError::invalid(key, "Expected an array of stop strings."))?
            };
            if values.len() > 5 {
                return Err(ApiError::invalid(
                    key,
                    "At most 5 stop strings are allowed.",
                ));
            }
            for value in values {
                let stop = value
                    .as_str()
                    .ok_or_else(|| ApiError::invalid(key, "Expected stop strings."))?;
                if stop.len() > 1024 {
                    return Err(ApiError::invalid(
                        key,
                        "Each stop string must be at most 1024 UTF-8 bytes.",
                    ));
                }
            }
        }
    }
    // Existing clients rely on the deployed Shim's fixed-parameter adapter.
    // Normalize explicit values before dispatch; absent fields stay absent.
    let mut fixed = vec![("temperature", json!(1.0)), ("top_p", json!(0.95))];
    if matches!(api, Api::Chat | Api::Responses) {
        fixed.extend([
            ("frequency_penalty", json!(0)),
            ("presence_penalty", json!(0)),
        ]);
    }
    if api == Api::Chat {
        fixed.push(("n", json!(1)));
    }
    for (key, value) in fixed {
        if api == Api::Responses
            && key == "top_p"
            && obj.get(key).and_then(Value::as_f64) == Some(0.0)
        {
            continue;
        }
        if obj.get(key).is_some_and(|v| v.as_f64() != value.as_f64()) {
            // Do not include the caller's value in diagnostics.
            rewrites.push(format!("force_sampling:{key}={value}"));
            obj.insert(key.into(), value);
        }
    }
    if obj.contains_key("thinking")
        && !(api == Api::Messages
            && (obj["thinking"] == json!({"type":"disabled"})
                || obj["thinking"]["type"] == "adaptive"
                || obj["thinking"]["type"] == "enabled"
                    && obj["thinking"]["budget_tokens"]
                        .as_u64()
                        .is_some_and(|v| v >= 1024)))
    {
        return Err(ApiError::invalid(
            "thinking",
            "This model always reasons; use reasoning effort low, high or max.",
        ));
    }
    let mut template_effort: Option<String> = None;
    if let Some(kwargs) = obj.get("chat_template_kwargs").and_then(Value::as_object) {
        for key in ["thinking", "enable_thinking"] {
            if kwargs.get(key).is_some_and(|v| v != &Value::Bool(true)) {
                return Err(ApiError::invalid(
                    format!("chat_template_kwargs.{key}"),
                    "This model requires reasoning to remain enabled.",
                ));
            }
        }
        for key in ["reasoning_effort", "thinking_effort"] {
            if let Some(value) = kwargs.get(key) {
                let effort = value
                    .as_str()
                    .filter(|v| *v != "none" && EFFORTS.contains(v))
                    .ok_or_else(|| {
                        ApiError::invalid(
                            format!("chat_template_kwargs.{key}"),
                            "Expected low, high or max.",
                        )
                    })?;
                if template_effort.as_ref().is_some_and(|old| old != effort) {
                    return Err(ApiError::invalid(
                        format!("chat_template_kwargs.{key}"),
                        "Conflicting reasoning effort controls.",
                    ));
                }
                template_effort = Some(effort.into());
            }
        }
    }
    let (parent_name, key) = match api {
        Api::Chat => (None, "reasoning_effort"),
        Api::Responses => (Some("reasoning"), "effort"),
        _ => (Some("output_config"), "effort"),
    };
    if api == Api::Chat {
        if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
            for message in messages {
                if message.get("role").and_then(Value::as_str) == Some("developer") {
                    message["role"] = json!("system");
                    rewrites.push("developer->system".into());
                }
            }
        }
    }
    let parent = if let Some(name) = parent_name {
        obj.entry(name)
            .or_insert(json!({}))
            .as_object_mut()
            .ok_or_else(|| ApiError::invalid(name, "Expected an object."))?
    } else {
        &mut *obj
    };
    let default_effort = template_effort.as_deref().unwrap_or("max");
    let effort = if let Some(value) = parent.get(key) {
        value
            .as_str()
            .filter(|v| EFFORTS.contains(v) && !(api == Api::Messages && *v == "none"))
            .ok_or_else(|| {
                ApiError::invalid(
                    parent_name.map_or_else(|| key.into(), |n| format!("{n}.{key}")),
                    "Expected low, high or max.",
                )
            })?
    } else {
        default_effort
    };
    if template_effort.as_ref().is_some_and(|v| v != effort) {
        return Err(ApiError::invalid(
            "chat_template_kwargs",
            "Conflicting public and template reasoning effort controls.",
        ));
    }
    if !parent.contains_key(key) {
        parent.insert(key.into(), json!(effort));
        rewrites.push(
            if template_effort.is_some() {
                "effort:template->public"
            } else {
                "effort:default->max"
            }
            .into(),
        );
    }
    if let Some(kwargs) = obj
        .get_mut("chat_template_kwargs")
        .and_then(Value::as_object_mut)
    {
        for key in [
            "thinking",
            "enable_thinking",
            "reasoning_effort",
            "thinking_effort",
        ] {
            kwargs.remove(key);
        }
        if kwargs.is_empty() {
            obj.remove("chat_template_kwargs");
        }
    }
    if let Some(choice) = obj.get("tool_choice") {
        let valid = match api {
            Api::Messages => choice.as_object().is_some_and(|v| {
                !v.contains_key("name")
                    && matches!(
                        v.get("type").and_then(Value::as_str),
                        Some("auto" | "any" | "none")
                    )
            }),
            Api::Responses => choice == "auto",
            _ => matches!(choice.as_str(), Some("auto" | "none" | "required")),
        };
        if !valid {
            return Err(ApiError::invalid(
                "tool_choice",
                "This tool choice is not supported by this model and endpoint.",
            ));
        }
    }
    if api == Api::Responses {
        obj.entry("stream").or_insert(json!(false));
    }
    if api == Api::Chat && obj.get("stream") == Some(&Value::Bool(true)) {
        if let Some(include) = stream_usage {
            if !obj.contains_key("stream_options") {
                obj.insert("stream_options".into(), json!({"include_usage":include}));
            } else if let Some(opts) = obj.get_mut("stream_options").and_then(Value::as_object_mut)
            {
                opts.entry("include_usage").or_insert(json!(include));
            }
        }
    }
    Ok(rewrites)
}

fn normalize_allowed_tools(body: &mut Value) -> Result<bool, ApiError> {
    if body.pointer("/tool_choice/type").and_then(Value::as_str) != Some("allowed_tools") {
        return Ok(false);
    }
    let error = || {
        ApiError::invalid(
            "tool_choice.allowed_tools",
            "Expected auto or required and a nonempty list of uniquely declared function tools.",
        )
    };
    let allowed = body
        .pointer("/tool_choice/allowed_tools")
        .ok_or_else(error)?;
    let mode = allowed
        .get("mode")
        .and_then(Value::as_str)
        .filter(|mode| matches!(*mode, "auto" | "required"))
        .ok_or_else(error)?
        .to_owned();
    let selectors = allowed
        .get("tools")
        .and_then(Value::as_array)
        .filter(|tools| !tools.is_empty() && tools.len() <= 128)
        .ok_or_else(error)?;
    let declared = body
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(error)?;
    let mut names = std::collections::HashSet::new();
    for selector in selectors {
        if selector.get("type").and_then(Value::as_str) != Some("function") {
            return Err(error());
        }
        let name = selector
            .pointer("/function/name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(error)?;
        if !names.insert(name)
            || declared
                .iter()
                .filter(|tool| {
                    tool.get("type").and_then(Value::as_str) == Some("function")
                        && tool.pointer("/function/name").and_then(Value::as_str) == Some(name)
                })
                .count()
                != 1
        {
            return Err(error());
        }
    }
    let selected: Vec<_> = declared
        .iter()
        .filter(|tool| {
            tool.get("type").and_then(Value::as_str) == Some("function")
                && tool
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| names.contains(name))
        })
        .cloned()
        .collect();
    body["tools"] = json!(selected);
    body["tool_choice"] = json!(mode);
    Ok(true)
}

pub fn image_detail(part: &mut Value, path: &str) -> Result<(), ApiError> {
    if let Some(url) = part
        .get("image_url")
        .and_then(|v| v.get("url"))
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        part["image_url"] = json!(url);
    }
    if part
        .get("detail")
        .is_some_and(|v| !matches!(v.as_str(), Some("auto" | "low" | "high" | "original")))
    {
        return Err(ApiError::invalid(
            format!("{path}.detail"),
            "Expected auto, low, high or original.",
        ));
    }
    if let Some(obj) = part.as_object_mut() {
        obj.entry("detail").or_insert(json!("auto"));
    }
    Ok(())
}
