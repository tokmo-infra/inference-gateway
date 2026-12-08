//! Kimi exposes its public reasoning text through the Responses summary channel.
use serde_json::{Value, json};

pub fn requested(body: &Value) -> bool {
    matches!(
        body.pointer("/reasoning/summary").and_then(Value::as_str),
        Some("auto" | "concise" | "detailed")
    )
}

fn item(value: &mut Value) {
    if value["type"] != "reasoning"
        || value
            .get("summary")
            .is_some_and(|v| !v.is_null() && v != &json!([]))
    {
        return;
    }
    let Some(parts) = value.get("content").and_then(Value::as_array) else {
        return;
    };
    if parts.is_empty()
        || parts
            .iter()
            .any(|p| p["type"] != "reasoning_text" || !p["text"].is_string())
    {
        return;
    }
    value["summary"] = json!(
        parts
            .iter()
            .map(|p| {
                let mut part = p.clone();
                part["type"] = json!("summary_text");
                part
            })
            .collect::<Vec<_>>()
    );
    value.as_object_mut().unwrap().remove("content");
}

pub fn response(value: &mut Value) {
    if let Some(output) = value.get_mut("output").and_then(Value::as_array_mut) {
        for value in output {
            item(value);
        }
    }
}

/// One input event still yields one event; sequence numbers and SSE metadata stay intact.
pub fn event(value: &mut Value) {
    if let Some(response_value) = value.get_mut("response") {
        response(response_value);
    }
    if let Some(item_value) = value.get_mut("item") {
        item(item_value);
    }
    let kind = match value["type"].as_str() {
        Some("response.reasoning_text.delta") => "response.reasoning_summary_text.delta",
        Some("response.reasoning_text.done") => "response.reasoning_summary_text.done",
        Some("response.content_part.added") if value["part"]["type"] == "reasoning_text" => {
            "response.reasoning_summary_part.added"
        }
        Some("response.content_part.done") if value["part"]["type"] == "reasoning_text" => {
            "response.reasoning_summary_part.done"
        }
        _ => return,
    };
    value["type"] = json!(kind);
    if let Some(index) = value.as_object_mut().unwrap().remove("content_index") {
        value["summary_index"] = index;
    }
    if let Some(part) = value.get_mut("part") {
        part["type"] = json!("summary_text");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_only_reasoning_and_preserves_existing_summary() {
        let existing = json!({"type":"reasoning","summary":[{"type":"summary_text","text":"native"}],"content":[{"type":"reasoning_text","text":"full"}]});
        let message =
            json!({"type":"message","content":[{"type":"output_text","text":"reasoning_text"}]});
        let mut value = json!({"output":[existing.clone(), message.clone(), {"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"真实文本"}]}]});
        response(&mut value);
        assert_eq!(value["output"][0], existing);
        assert_eq!(value["output"][1], message);
        assert_eq!(value["output"][2]["summary"][0]["text"], "真实文本");
        assert!(value["output"][2].get("content").is_none());
        let once = value.clone();
        response(&mut value);
        assert_eq!(value, once);
    }
}
