//! Official GLM 5.3 controls over the existing native backend endpoints.
use crate::error::invalid;
use crate::{error::ApiError, media, protocol::Api};
use serde_json::{Value, json};

pub fn supports(model: &str) -> bool {
    super::Model::lookup(model).glm()
}

pub fn apply(body: &mut Value, api: Api) -> Result<Vec<String>, ApiError> {
    let contract = super::Model::lookup(body["model"].as_str().unwrap_or_default());
    apply_resolved(body, api, contract)
}
pub(crate) fn apply_resolved(
    body: &mut Value,
    api: Api,
    contract: &super::Model,
) -> Result<Vec<String>, ApiError> {
    if contract.adapter == super::Adapter::GlmText
        && let Some(slot) = media::slots_for(body, api, contract).first()
    {
        return invalid(&slot.location, "GLM-5.3 accepts text input only.");
    }
    let obj = body
        .as_object_mut()
        .ok_or_else(|| ApiError::invalid("", "Expected an object."))?;
    if obj.get("stream").is_some_and(|v| !v.is_boolean()) {
        return invalid("stream", "Expected a boolean.");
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
            return invalid(
                "thinking.type",
                "This model requires thinking to remain enabled.",
            );
        }
        if let Some(value) = control.get("clear_thinking") {
            clear = Some(value.as_bool().ok_or_else(|| {
                ApiError::invalid("thinking.clear_thinking", "Expected a boolean.")
            })?);
        }
    }
    let kwargs = obj
        .get("chat_template_kwargs")
        .map(|v| {
            v.as_object()
                .ok_or_else(|| ApiError::invalid("chat_template_kwargs", "Expected an object."))
        })
        .transpose()?;
    let template_effort = super::effort::template_grade(
        kwargs,
        "This model requires thinking to remain enabled.",
        false,
    )?;
    let (map, key, path) = super::effort::public_grade(obj, api)?;
    let legacy_none = map.get(key).and_then(Value::as_str) == Some("none");
    let effort = match map.get(key) {
        // Older clients send `none`. GLM 5.3 always thinks; use its lowest native effort.
        Some(_) if legacy_none => "low".into(),
        Some(value) => valid_effort(value, path)?,
        None => template_effort.clone().unwrap_or_else(|| "max".into()),
    };
    if template_effort
        .as_ref()
        .is_some_and(|value| value != &effort)
    {
        return invalid(
            "chat_template_kwargs",
            "Conflicting reasoning effort controls.",
        );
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
            return invalid(
                "thinking.clear_thinking",
                "Conflicting clear_thinking controls.",
            );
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
