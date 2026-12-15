use crate::error::ApiError;
use serde_json::{Value, json};

/// Explicit public Responses controls, captured before applying model policy.
/// The engine still receives its effective controls, and omitted values still
/// use the response metadata reported by the backend.
#[derive(Default)]
pub struct ResponseEcho {
    temperature: Option<Value>,
    top_p: Option<Value>,
    effort: Option<Value>,
    pub(crate) canonical_low: bool,
}

impl ResponseEcho {
    pub fn capture(body: &Value) -> Self {
        let effort = body.pointer("/reasoning/effort").filter(|v| {
            matches!(
                v.as_str(),
                Some("none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
            )
        });
        Self {
            temperature: body
                .get("temperature")
                .filter(|v| v.as_f64().is_some_and(|n| (0.0..=2.0).contains(&n)))
                .cloned(),
            top_p: body
                .get("top_p")
                .filter(|v| v.as_f64().is_some_and(|n| (0.0..=1.0).contains(&n)))
                .cloned(),
            effort: effort.cloned(),
            canonical_low: false,
        }
    }

    pub fn project(&self, response: &mut Value) {
        let Some(response) = response.as_object_mut() else {
            return;
        };
        // Dynamo's JSON encoder widens f32 to f64, while SSE uses the
        // shortest decimal. Canonicalize only this exact representation.
        // Never supply a missing field or conceal a different engine value.
        if self.canonical_low && self.temperature.is_none()
            && response.get("temperature").and_then(Value::as_f64) == Some(f64::from(0.1_f32))
        {
            response.insert("temperature".into(), json!(0.1));
        }
        for (key, value) in [("temperature", &self.temperature), ("top_p", &self.top_p)] {
            if let Some(value) = value {
                response.insert(key.into(), value.clone());
            }
        }
        if let Some(effort) = &self.effort {
            let reasoning = response.entry("reasoning").or_insert(Value::Null);
            if reasoning.is_null() {
                *reasoning = json!({});
            }
            if let Some(reasoning) = reasoning.as_object_mut() {
                reasoning.insert("effort".into(), effort.clone());
            }
        }
    }
}

// Dynamo rejects a non-null max_tool_calls. The Responses limit counts built-in
// tool calls only, so it has no effect when only client functions are declared.
pub(crate) fn omit_builtin_tool_limit_for_client_functions(
    body: &mut Value,
) -> Result<(), ApiError> {
    let Some(obj) = body.as_object_mut() else {
        return Ok(());
    };
    let Some(limit) = obj.get("max_tool_calls") else {
        return Ok(());
    };
    // A search result can introduce more tools. Opaque references can hide one.
    // Preserve the limit unless the complete declaration set is visible here.
    if [
        "conversation",
        "previous_response_id",
        "prompt",
        "previous_input_messages",
    ]
    .iter()
    .any(|key| obj.get(*key).is_some_and(|v| !v.is_null()))
        || obj
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    matches!(
                        item["type"].as_str(),
                        Some("tool_search_output" | "item_reference")
                    )
                })
            })
    {
        return Ok(());
    }
    if !obj
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            !tools.is_empty()
                && tools
                    .iter()
                    .all(|tool| tool.get("type").and_then(Value::as_str) == Some("function"))
        })
    {
        return Ok(());
    }
    // Match the backend's Option<u32> wire range, with a positive lower bound.
    if !limit.is_null()
        && !limit
            .as_u64()
            .is_some_and(|n| (1..=u64::from(u32::MAX)).contains(&n))
    {
        return Err(ApiError::invalid(
            "max_tool_calls",
            "Expected a positive integer no greater than 4294967295, or null.",
        ));
    }
    obj.remove("max_tool_calls");
    Ok(())
}

fn unwrap_function(value: &mut Value, path: &str) -> Result<(), ApiError> {
    let Some(obj) = value.as_object_mut() else {
        return Ok(());
    };
    if obj.get("type").and_then(Value::as_str) != Some("function") || !obj.contains_key("function")
    {
        return Ok(());
    }
    let nested = obj.remove("function").unwrap();
    let nested = nested.as_object().ok_or_else(|| {
        ApiError::invalid(format!("{path}.function"), "Expected a function object.")
    })?;
    let mut names: Vec<_> = nested.keys().collect();
    names.sort();
    for key in names {
        if key == "function" {
            return Err(ApiError::invalid(
                format!("{path}.function"),
                "Unexpected second function wrapper.",
            ));
        }
        if obj.get(key).is_some_and(|old| old != &nested[key]) {
            return Err(ApiError::invalid(
                format!("{path}.{key}"),
                "Conflicting nested and top-level function fields.",
            ));
        }
        obj.entry(key.clone())
            .or_insert_with(|| nested[key].clone());
    }
    Ok(())
}

pub fn normalize(body: &mut Value) -> Result<(), ApiError> {
    let obj = body
        .as_object_mut()
        .ok_or_else(|| ApiError::invalid("", "Request body must be an object."))?;
    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
        for (i, tool) in tools.iter_mut().enumerate() {
            unwrap_function(tool, &format!("tools[{i}]"))?;
        }
    }
    if let Some(choice) = obj.get_mut("tool_choice") {
        unwrap_function(choice, "tool_choice")?;
    }
    if let Some(items) = obj.get_mut("input").and_then(Value::as_array_mut) {
        for item in items {
            if let Some(item) = item.as_object_mut() {
                let is_output =
                    item.get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|parts| {
                            !parts.is_empty()
                                && parts.iter().all(|p| {
                                    matches!(
                                        p.get("type").and_then(Value::as_str),
                                        Some("output_text" | "refusal")
                                    )
                                })
                        });
                if !item.contains_key("type")
                    && item.get("role").and_then(Value::as_str) == Some("assistant")
                    && is_output
                {
                    item.insert("type".into(), Value::String("message".into()));
                }
            }
        }
    }
    Ok(())
}
