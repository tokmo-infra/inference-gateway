use crate::error::ApiError;
use serde_json::Value;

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
