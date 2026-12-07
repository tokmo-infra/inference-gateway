use crate::error::ApiError;
use serde_json::{Value, json};

/// Partial is an engine prompt continuation, never response-prefix stripping.
pub(super) fn normalize(body: &mut Value) -> Result<bool, ApiError> {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return Ok(false);
    };
    let last = messages.len().saturating_sub(1);
    let mut partial = false;
    for (index, message) in messages.iter_mut().enumerate() {
        let Some(flag) = message.get("partial") else {
            continue;
        };
        let flag = flag.as_bool().ok_or_else(|| {
            ApiError::invalid(format!("messages.{index}.partial"), "Expected a boolean.")
        })?;
        if !flag {
            continue;
        }
        if index != last
            || message["role"] != "assistant"
            || message
                .get("tool_calls")
                .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
        {
            return Err(ApiError::invalid(
                format!("messages.{index}.partial"),
                "Partial requires a final assistant text message without tool calls.",
            ));
        }
        if let Some(parts) = message["content"].as_array() {
            let mut text = String::new();
            for part in parts {
                if part["type"] != "text" || !part["text"].is_string() {
                    return Err(ApiError::invalid(
                        format!("messages.{index}.content"),
                        "Partial requires text content.",
                    ));
                }
                text.push_str(part["text"].as_str().unwrap());
            }
            message["content"] = json!(text);
        }
        if !message["content"].is_string() {
            return Err(ApiError::invalid(
                format!("messages.{index}.content"),
                "Partial requires text content.",
            ));
        }
        partial = true;
    }
    if !partial {
        return Ok(false);
    }
    if body
        .get("tool_choice")
        .is_some_and(|v| v != "auto" && v != "none")
    {
        return Err(ApiError::invalid(
            "tool_choice",
            "Partial text continuation cannot require a tool call.",
        ));
    }
    body["continue_final_message"] = json!(true);
    body["add_generation_prompt"] = json!(false);
    body["echo"] = json!(false);
    // Definitions remain available to parse historical tool calls. No new
    // tool invocation can occur inside an already-open text response.
    if body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|v| !v.is_empty())
        || body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m.get("tools").is_some())
    {
        body["tool_choice"] = json!("none");
    }
    Ok(true)
}
