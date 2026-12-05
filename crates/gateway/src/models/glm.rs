//! Official GLM 5.3 controls over the existing native backend endpoints.
use crate::{error::ApiError, media, protocol::Api};
use serde_json::{Value, json};

pub fn supports(model: &str) -> bool {
    matches!(model, "glm-5.3" | "glm-5.3-flash")
}

pub fn apply(body: &mut Value, api: Api) -> Result<Vec<String>, ApiError> {
    if body["model"] == "glm-5.3" {
        if let Some(slot) = media::slots(body, api).first() {
            return Err(ApiError::invalid(
                &slot.location,
                "GLM-5.3 accepts text input only.",
            ));
        }
    }
    let obj = body
        .as_object_mut()
        .ok_or_else(|| ApiError::invalid("", "Expected an object."))?;
    if obj.get("stream").is_some_and(|v| !v.is_boolean()) {
        return Err(ApiError::invalid("stream", "Expected a boolean."));
    }
    let thinking = obj.get("thinking").cloned();
    let mut clear = None;
    if let Some(value) = thinking {
        let control = value
            .as_object()
            .ok_or_else(|| ApiError::invalid("thinking", "Expected an object."))?;
        if control
            .get("type")
            .is_some_and(|v| v != "enabled" && !(api == Api::Messages && v == "adaptive"))
        {
            return Err(ApiError::invalid(
                "thinking.type",
                "This model requires thinking to remain enabled.",
            ));
        }
        if let Some(value) = control.get("clear_thinking") {
            clear = Some(value.as_bool().ok_or_else(|| {
                ApiError::invalid("thinking.clear_thinking", "Expected a boolean.")
            })?);
        }
    }
    let mut template_effort = None;
    if let Some(value) = obj.get("chat_template_kwargs") {
        let kwargs = value
            .as_object()
            .ok_or_else(|| ApiError::invalid("chat_template_kwargs", "Expected an object."))?;
        for key in ["thinking", "enable_thinking"] {
            if kwargs.get(key).is_some_and(|v| v != &Value::Bool(true)) {
                return Err(ApiError::invalid(
                    format!("chat_template_kwargs.{key}"),
                    "This model requires thinking to remain enabled.",
                ));
            }
        }
        for key in ["reasoning_effort", "thinking_effort"] {
            if let Some(value) = kwargs.get(key) {
                let effort = valid_effort(value, &format!("chat_template_kwargs.{key}"))?;
                if template_effort.as_ref().is_some_and(|old| old != &effort) {
                    return Err(ApiError::invalid(
                        "chat_template_kwargs",
                        "Conflicting reasoning effort controls.",
                    ));
                }
                template_effort = Some(effort);
            }
        }
    }
    let (parent, key) = match api {
        Api::Chat => (None, "reasoning_effort"),
        Api::Responses => (Some("reasoning"), "effort"),
        _ => (Some("output_config"), "effort"),
    };
    let map = if let Some(name) = parent {
        obj.entry(name)
            .or_insert(json!({}))
            .as_object_mut()
            .ok_or_else(|| ApiError::invalid(name, "Expected an object."))?
    } else {
        &mut *obj
    };
    let legacy_none = map.get(key).and_then(Value::as_str) == Some("none");
    let effort = match map.get(key) {
        // Older clients send `none`. GLM 5.3 always thinks; use its lowest native effort.
        Some(_) if legacy_none => "low".into(),
        Some(value) => valid_effort(
            value,
            &parent.map_or_else(|| key.to_owned(), |p| format!("{p}.{key}")),
        )?,
        None => template_effort.clone().unwrap_or_else(|| "max".into()),
    };
    if template_effort
        .as_ref()
        .is_some_and(|value| value != &effort)
    {
        return Err(ApiError::invalid(
            "chat_template_kwargs",
            "Conflicting reasoning effort controls.",
        ));
    }
    map.insert(key.into(), json!(effort));
    let kwargs = obj
        .entry("chat_template_kwargs")
        .or_insert(json!({}))
        .as_object_mut()
        .unwrap();
    kwargs.insert("enable_thinking".into(), json!(true));
    kwargs.insert("reasoning_effort".into(), json!(effort));
    kwargs.remove("thinking_effort");
    if let Some(value) = clear {
        if kwargs
            .get("clear_thinking")
            .is_some_and(|old| old != &json!(value))
        {
            return Err(ApiError::invalid(
                "thinking.clear_thinking",
                "Conflicting clear_thinking controls.",
            ));
        }
        kwargs.insert("clear_thinking".into(), json!(value));
    }
    let field = if api == Api::Responses {
        "input"
    } else {
        "messages"
    };
    if let Some(messages) = obj.get_mut(field).and_then(Value::as_array_mut) {
        for message in messages {
            if message["role"] == "developer" {
                message["role"] = json!("system");
            }
        }
    }
    let mut labels = vec!["glm:official-first".into()];
    if legacy_none {
        labels.push("glm:effort:none->low".into());
    }
    Ok(labels)
}

fn valid_effort(value: &Value, name: &str) -> Result<String, ApiError> {
    value
        .as_str()
        .filter(|v| matches!(*v, "low" | "high" | "max"))
        .map(str::to_owned)
        .ok_or_else(|| ApiError::invalid(name, "Expected low, high or max."))
}
