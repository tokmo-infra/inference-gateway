//! Bounded error summaries for diagnostics. Body capture has a separate storage policy.
use super::{Api, diagnostics};
use crate::error::ApiError;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub fn identifier(value: &str) -> Option<&str> {
    (!value.is_empty()
        && value.len() <= 160
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-[]".contains(&b)))
    .then_some(value)
}

pub fn message(value: &str) -> String {
    static QUOTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`[^`]*`"#).unwrap());
    static URL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(?:https?://|data:)[^\s<>]+").unwrap());
    static SECRET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:authorization|proxy-authorization|api[_-]?key|password|secret|cookie|access[_-]?token|bearer)\b\s*[:= ]\s*\S+.*").unwrap()
    });
    static OPAQUE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:\bsk-[A-Za-z0-9_-]+|[A-Za-z0-9_+/=-]{40,})").unwrap());
    let text: String = value.chars().take(4096).collect();
    let lower = text.to_ascii_lowercase();
    // Pydantic may stringify the rejected value, including an entire prompt.
    let end = [
        "input_value=",
        "input_value:",
        "\"input\":",
        "'input':",
        "request_body=",
        "messages=",
        "prompt=",
        "content=",
    ]
    .into_iter()
    .filter_map(|marker| lower.find(marker))
    .min()
    .unwrap_or(text.len());
    let text = URL.replace_all(&text[..end], "[url omitted]");
    let text = SECRET.replace_all(&text, "[credential omitted]");
    let text = QUOTED.replace_all(&text, "[quoted value omitted]");
    let text = OPAQUE.replace_all(&text, "[opaque value omitted]");
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(1024)
        .collect()
}

pub fn local(error: &ApiError) -> Value {
    json!({"code":identifier(&error.code),"param":error.param.as_deref().and_then(identifier),
           "message":message(&error.message)})
}

pub fn upstream(value: &Value, api: Api) -> Value {
    let error = value
        .get("error")
        .filter(|v| v.is_object())
        .or_else(|| value.get("response").and_then(|r| r.get("error")))
        .unwrap_or(value);
    let mut result = json!({
        "code":error.get("code").and_then(Value::as_str).and_then(identifier),
        "type":error.get("type").and_then(Value::as_str).and_then(identifier),
        "param":diagnostics::parameter(value,api).or_else(||diagnostics::parameter(&value["response"],api)),
        "message":error.get("message").and_then(Value::as_str)
            .or_else(||value.get("detail").and_then(Value::as_str))
            .or_else(||value.get("error").and_then(Value::as_str)).map(message),
    });
    if let Some(details) = value.get("detail").and_then(Value::as_array) {
        result["validation_errors"] = json!(details.iter().take(4).map(|detail| {
            let location = detail.get("loc").and_then(Value::as_array)
                .filter(|loc|loc.len()<=13).cloned().unwrap_or_default();
            let location = diagnostics::parameter(&json!({"detail":[{"loc":location}]}),api);
            json!({"param":location,"type":detail.get("type").and_then(Value::as_str).and_then(identifier),
                   "message":detail.get("msg").and_then(Value::as_str).map(message)})
        }).collect::<Vec<_>>());
        result["validation_error_count"] = json!(details.len());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_diagnostic_fields_without_request_values() {
        let source = json!({"error":{"code":"invalid_value","param":"max_tokens","message":"max_tokens must be positive","api_key":"private-key"},"messages":[{"content":"private-prompt"}]});
        let result = upstream(&source, Api::Chat);
        assert_eq!(result["param"], "max_tokens");
        assert_eq!(result["message"], "max_tokens must be positive");
        assert!(!result.to_string().contains("private-"));
    }
    #[test]
    fn removes_validation_inputs_and_limits_error_lists() {
        let detail = json!({"loc":["body","messages",0,"content"],"type":"string_type","msg":"Input should be a valid string","input":"private-prompt","ctx":{"secret":"private-key"}});
        let result = upstream(&json!({"detail":vec![detail;20]}), Api::Chat);
        assert_eq!(result["validation_errors"].as_array().unwrap().len(), 4);
        assert_eq!(
            result["validation_errors"][0]["param"],
            "messages[0].content"
        );
        assert!(!result.to_string().contains("private-"));
    }
    #[test]
    fn redacts_embedded_values_urls_and_credential_fragments() {
        for text in [
            "bad value 'private-prompt'",
            "bad value \"private-prompt\"",
            "invalid [type=value_error, input_value=private-prompt]",
            "bad https://example.invalid/private-url?secret=private-key",
            "error Authorization: Bearer private-key",
            "bad sk-private-key",
        ] {
            assert!(!message(text).contains("private-"), "{}", message(text));
        }
        assert!(message(&"界".repeat(10000)).chars().count() <= 1024);
        assert!(identifier("bad\nvalue").is_none());
    }
}
