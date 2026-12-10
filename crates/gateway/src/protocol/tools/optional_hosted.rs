//! Accept optional hosted capabilities without advertising or executing them.
//! The backend receives no external endpoint, credentials, or caller-provided tool description.
use super::{MAX_TOOLS, fields};
use serde_json::Value;
use std::collections::BTreeSet;

fn declaration(t: &Value) -> Option<&'static str> {
    let string = |key: &str| t.get(key).and_then(Value::as_str);
    let literal = |allowed: &[&str]| fields(t, allowed).is_ok();
    match string("type")? {
        "apply_patch" | "computer" | "shell" | "programmatic_tool_calling" | "image_generation"
            if literal(&["type"]) =>
        {
            match string("type")? {
                "apply_patch" => Some("apply_patch"),
                "computer" => Some("computer"),
                "shell" => Some("shell"),
                "image_generation" => Some("image_generation"),
                _ => Some("programmatic_tool_calling"),
            }
        }
        "code_interpreter"
            if literal(&["type", "container"])
                && t["container"]
                    .as_object()
                    .is_some_and(|c| c.len() == 1 && t["container"]["type"] == "auto") =>
        {
            Some("code_interpreter")
        }
        "computer_use_preview"
            if literal(&["type", "display_width", "display_height", "environment"])
                && ["display_width", "display_height"].iter().all(|k| {
                    t.get(*k)
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n > 0 && n <= u32::MAX as u64)
                })
                && matches!(
                    string("environment"),
                    Some("browser" | "linux" | "mac" | "windows")
                ) =>
        {
            Some("computer_use_preview")
        }
        "tool_search"
            if literal(&["type", "execution", "description"])
                && string("execution") == Some("server")
                && t.get("description").is_none_or(Value::is_string) =>
        {
            Some("tool_search")
        }
        "mcp"
            if literal(&["type", "server_label", "server_url"])
                && string("server_label").is_some_and(|s| !s.is_empty())
                && string("server_url")
                    .and_then(|s| url::Url::parse(s).ok())
                    .is_some_and(|u| {
                        u.scheme() == "https"
                            && u.has_host()
                            && u.username().is_empty()
                            && u.password().is_none()
                    }) =>
        {
            Some("mcp")
        }
        _ => None,
    }
}

pub(crate) fn apply(body: &mut Value) -> bool {
    let Some(ts) = body.get("tools").and_then(Value::as_array) else {
        return false;
    };
    if ts.is_empty()
        || ts.len() > MAX_TOOLS
        || body
            .get("tool_choice")
            .is_some_and(|v| v != "auto" && v != "none")
        || [
            "previous_response_id",
            "conversation",
            "previous_input_messages",
            "prompt",
            "max_tool_calls",
        ]
        .iter()
        .any(|k| body.get(*k).is_some_and(|v| !v.is_null()))
        || !body.get("input").is_some_and(Value::is_string)
        || body
            .get("instructions")
            .is_some_and(|v| !v.is_string() && !v.is_null())
    {
        return false;
    }
    let Some(names) = ts.iter().map(declaration).collect::<Option<BTreeSet<_>>>() else {
        return false;
    };
    let names = names.into_iter().collect::<Vec<_>>().join(", ");
    let msg = format!(
        "No executor is available for these tools: {names}. If asked to use them, explain the limitation. Do not claim to have run a tool or return invented tool results."
    );
    let prior = body["instructions"].as_str().unwrap_or("");
    let msg = if prior.is_empty() {
        msg
    } else {
        format!("{prior}\n\n{msg}")
    };
    let obj = body.as_object_mut().unwrap();
    obj.insert("instructions".to_owned(), msg.into());
    obj.remove("tools");
    obj.remove("tool_choice");
    // No calls of these types can exist on this simple, inline text turn.
    // Keep every unrelated include selector for normal backend validation.
    if let Some(Value::Array(inc)) = obj.get_mut("include") {
        inc.retain(|v| {
            !matches!(
                v.as_str(),
                Some("code_interpreter_call.outputs" | "computer_call_output.output.image_url")
            )
        });
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn optional_only_and_no_execution() {
        let mut b = json!({"input":"hello","instructions":"Reply in Chinese.","tools":[{"type":"mcp","server_label":"private-label","server_url":"https://example.com/private-path"},{"type":"code_interpreter","container":{"type":"auto"}}],"include":["code_interpreter_call.outputs","reasoning.encrypted_content"],"tool_choice":"auto"});
        assert!(apply(&mut b));
        assert!(b.get("tools").is_none());
        assert!(
            b["instructions"]
                .as_str()
                .unwrap()
                .starts_with("Reply in Chinese.")
        );
        assert!(!b.to_string().contains("private-path"));
        assert_eq!(b["include"], json!(["reasoning.encrypted_content"]));
    }
    #[test]
    fn leave_strict_and_unsupported_contracts_to_normal_validation() {
        let base = json!({"input":"hi","tools":[{"type":"shell"}]});
        for (key, val) in [
            ("tool_choice", json!("required")),
            ("previous_response_id", json!("resp_previous")),
            ("tool_choice", json!({"type":"shell"})),
            ("tools", json!([{"type":"shell"},{"type":"web_search"}])),
            (
                "tools",
                json!([{"type":"shell","environment":{"type":"local"}}]),
            ),
            (
                "tools",
                json!([{"type":"mcp","server_label":"x","server_url":"https://example.com","headers":{"X":"y"}}]),
            ),
            (
                "tools",
                json!([{"type":"function","name":"local"},{"type":"shell"}]),
            ),
            (
                "input",
                json!([{"type":"input_image","image_url":"https://example.com/i"}]),
            ),
        ] {
            let mut b = base.clone();
            b[key] = val;
            let before = b.clone();
            assert!(!apply(&mut b));
            assert_eq!(before, b);
        }
    }
}
