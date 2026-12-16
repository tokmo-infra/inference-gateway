//! Record bounded field names and types only. Request values stay out of diagnostics.
use super::Api;
use serde_json::{Value, json};

const MAX_VISITS: usize = 256;
const MAX_ENTRIES: usize = 32;
const MAX_FINDINGS: usize = 8;
pub const MAX_BYTES: usize = 8192;

fn kind(value: Option<&Value>) -> &'static str {
    match value {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

// Unknown strings must never become a back door for storing prompt fragments.
fn label(value: Option<&Value>, roles: bool) -> &'static str {
    match (roles, value.and_then(Value::as_str)) {
        (true, Some("user")) => "user",
        (true, Some("assistant")) => "assistant",
        (true, Some("system")) => "system",
        (true, Some("developer")) => "developer",
        (true, Some("tool")) => "tool",
        (true, Some("function")) => "function",
        (false, Some("text")) => "text",
        (false, Some("input_text")) => "input_text",
        (false, Some("output_text")) => "output_text",
        (false, Some("image_url")) => "image_url",
        (false, Some("input_image")) => "input_image",
        (false, Some("image")) => "image",
        (false, Some("video_url")) => "video_url",
        (false, Some("input_video")) => "input_video",
        (false, Some("video")) => "video",
        (false, Some("input_audio")) => "input_audio",
        (false, Some("audio_url")) => "audio_url",
        (false, Some("audio")) => "audio",
        (false, Some("file")) => "file",
        (false, Some("input_file")) => "input_file",
        (false, Some("document")) => "document",
        (false, Some("tool_use")) => "tool_use",
        (false, Some("tool_result")) => "tool_result",
        (false, Some("thinking")) => "thinking",
        (false, Some("redacted_thinking")) => "redacted_thinking",
        (false, Some("reasoning")) => "reasoning",
        (false, Some("refusal")) => "refusal",
        (false, Some("message")) => "message",
        (false, Some("function_call")) => "function_call",
        (false, Some("function_call_output")) => "function_call_output",
        (false, Some("base64")) => "base64",
        (false, Some("url")) => "url",
        (_, Some(_)) => "other",
        _ => kind(value),
    }
}

fn url_kind(value: &Value) -> &'static str {
    match value.as_str() {
        Some(s) if s.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("data:")) => "data",
        Some(s)
            if s.get(..7)
                .is_some_and(|s| s.eq_ignore_ascii_case("http://")) =>
        {
            "http"
        }
        Some(s)
            if s.get(..8)
                .is_some_and(|s| s.eq_ignore_ascii_case("https://")) =>
        {
            "https"
        }
        Some(s) if s.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")) => "file",
        Some(s) if s.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("blob:")) => "blob",
        Some(_) => "other",
        None => kind(Some(value)),
    }
}

#[derive(Default)]
struct Collector {
    entries: Vec<Value>,
    findings: Vec<Value>,
    visits: usize,
    truncated: bool,
}
impl Collector {
    fn visit(&mut self) -> bool {
        if self.visits == MAX_VISITS {
            self.truncated = true;
            false
        } else {
            self.visits += 1;
            true
        }
    }
    fn entry(&mut self, path: &str, value: Option<&Value>) {
        if self.entries.len() == MAX_ENTRIES {
            self.truncated = true;
            return;
        }
        let mut row = json!({"path":path,"json_type":kind(value)});
        if let Some(value) = value {
            if let Some(a) = value.as_array() {
                row["length"] = json!(a.len());
            }
            if value.is_object() {
                let mut fields = serde_json::Map::new();
                for key in [
                    "role",
                    "type",
                    "content",
                    "text",
                    "image_url",
                    "video_url",
                    "source",
                    "input_audio",
                    "audio_url",
                    "file",
                    "file_id",
                    "url",
                    "data",
                    "format",
                    "media_type",
                    "detail",
                    "cache_control",
                    "tool_call_id",
                    "output",
                    "arguments",
                ] {
                    if let Some(field) = value.get(key) {
                        fields.insert(key.into(), json!(kind(Some(field))));
                    }
                }
                row["fields"] = Value::Object(fields);
                if value.get("role").is_some() {
                    row["role"] = json!(label(value.get("role"), true));
                }
                if value.get("type").is_some() {
                    row["block_type"] = json!(label(value.get("type"), false));
                }
                if let Some(url) = value.get("url") {
                    row["url_kind"] = json!(url_kind(url));
                }
            }
        }
        self.entries.push(row);
    }
    fn finding(&mut self, path: &str, expected: &str, value: Option<&Value>) {
        if self.findings.len() == MAX_FINDINGS {
            self.truncated = true;
            return;
        }
        self.findings.push(
            json!({"path":path,"expected":expected,"actual_type":kind(value),
            "block_type":if path.ends_with(".type"){Some(label(value,false))}else{None}}),
        );
    }
    fn field(&mut self, value: &Value, path: &str, key: &str, expected: &str, optional: bool) {
        let field = value.get(key);
        if optional && field.is_none_or(Value::is_null) {
            return;
        }
        if kind(field) != expected {
            self.finding(&format!("{path}.{key}"), expected, field);
        }
    }
    fn content(&mut self, value: Option<&Value>, path: &str, typed_chat: bool) {
        self.entry(path, value);
        let Some(parts) = value.and_then(Value::as_array) else {
            if typed_chat && !value.is_some_and(Value::is_string) {
                self.finding(path, "string_or_content_array", value);
            }
            return;
        };
        for (index, part) in parts.iter().enumerate() {
            if !self.visit() {
                break;
            }
            let location = format!("{path}[{index}]");
            self.entry(&location, Some(part));
            if typed_chat {
                if !part.is_object() {
                    self.finding(&location, "content_object", Some(part));
                } else {
                    match part.get("type").and_then(Value::as_str) {
                        Some("text") => self.field(part, &location, "text", "string", false),
                        Some(field @ ("image_url" | "video_url")) => {
                            self.field(part, &location, field, "object", false);
                            if let Some(object) = part.get(field).filter(|v| v.is_object()) {
                                let nested = format!("{location}.{field}");
                                self.field(object, &nested, "url", "string", false);
                                if field == "image_url" {
                                    self.field(object, &nested, "detail", "string", true);
                                }
                            }
                        }
                        _ => self.finding(
                            &format!("{location}.type"),
                            "text_or_image_url_or_video_url",
                            part.get("type"),
                        ),
                    }
                }
            }
            for field in ["image_url", "video_url", "source", "input_audio", "file"] {
                if let Some(value) = part.get(field) {
                    self.entry(&format!("{location}.{field}"), Some(value));
                    if value.is_string() && matches!(field, "image_url" | "video_url") {
                        if let Some(row) = self
                            .entries
                            .last_mut()
                            .filter(|r| r["path"] == format!("{location}.{field}"))
                        {
                            row["url_kind"] = json!(url_kind(value));
                        }
                    }
                }
            }
        }
    }
}

/// `typed_chat` describes the deployed Router's current content enum; findings
/// are diagnostic compatibility checks, not API validation or a rejection rule.
pub fn snapshot(body: &Value, api: Api, typed_chat: bool) -> Value {
    let mut c = Collector::default();
    let key = if api == Api::Responses {
        "input"
    } else {
        "messages"
    };
    c.entry(key, body.get(key));
    if let Some(messages) = body.get(key).and_then(Value::as_array) {
        for (index, item) in messages.iter().enumerate() {
            if !c.visit() {
                break;
            }
            let path = format!("{key}[{index}]");
            c.entry(&path, Some(item));
            let role = item.get("role").and_then(Value::as_str);
            let content = item.get("content");
            let required = match role {
                Some("user") => true,
                Some("system") => {
                    !(content.is_none_or(Value::is_null) && item.get("tools").is_some())
                }
                Some("assistant") => content.is_some_and(|v| !v.is_null()),
                _ => false,
            };
            if content.is_some() || matches!(role, Some("user" | "system" | "assistant")) {
                c.content(
                    content,
                    &format!("{path}.content"),
                    typed_chat && api == Api::Chat && required,
                );
            }
        }
    }
    if api == Api::Messages || api == Api::CountTokens {
        if body.get("system").is_some() {
            c.content(body.get("system"), "system", false);
        }
    }
    let mut result = json!({"api":api.endpoint(),"body_type":kind(Some(body)),
        "typed_chat_contract":typed_chat && api == Api::Chat,"entries":c.entries,
        "findings":c.findings,"visited_items":c.visits,"truncated":c.truncated,
        "max_visits":MAX_VISITS,"max_bytes":MAX_BYTES});
    while serde_json::to_vec(&result).unwrap().len() > MAX_BYTES {
        result["truncated"] = json!(true);
        if result["entries"].as_array_mut().unwrap().pop().is_none() {
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_null_object_unsupported_block_and_bad_field() {
        for (content, path, actual) in [
            (Value::Null, "messages[0].content", "null"),
            (
                json!({"text":"private-prompt"}),
                "messages[0].content",
                "object",
            ),
            (
                json!([{"type":"input_audio","input_audio":{"data":"private-audio","format":"wav"}}]),
                "messages[0].content[0].type",
                "string",
            ),
            (
                json!([{"type":"text","text":42}]),
                "messages[0].content[0].text",
                "number",
            ),
            (
                json!([{"type":"image_url","image_url":{"url":null}}]),
                "messages[0].content[0].image_url.url",
                "null",
            ),
        ] {
            let result = snapshot(
                &json!({"messages":[{"role":"user","content":content}]}),
                Api::Chat,
                true,
            );
            assert_eq!(result["findings"][0]["path"], path);
            assert_eq!(result["findings"][0]["actual_type"], actual);
            assert!(!result.to_string().contains("private-"));
        }
    }

    #[test]
    fn accepts_current_router_shapes_without_recording_values() {
        let body = json!({"messages":[{"role":"user","content":[
            {"type":"text","text":"private-prompt"},
            {"type":"image_url","image_url":{"url":"https://private.example/?key=private-key","detail":"private-detail"}},
            {"type":"video_url","video_url":{"url":"data:private-video"}}
        ]},{"role":"assistant","content":null},{"role":"system","tools":[]}],"api_key":"private-key"});
        let before = body.clone();
        let result = snapshot(&body, Api::Chat, true);
        assert_eq!(body, before);
        assert_eq!(result["findings"], json!([]));
        assert!(!result.to_string().contains("private"));
        assert!(result.to_string().contains("https"));
    }

    #[test]
    fn covers_three_protocols_and_unknown_labels_without_values() {
        for (api, body) in [
            (
                Api::Chat,
                json!({"messages":[{"role":"private-role","content":[{"type":"private-type","private-key":"private-value"}]}]}),
            ),
            (
                Api::Responses,
                json!({"input":[{"role":"user","content":[{"type":"input_text","text":"private-text"}]}]}),
            ),
            (
                Api::Messages,
                json!({"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","data":"private-image","media_type":"private-type"}}]}],"system":"private-system"}),
            ),
        ] {
            let result = snapshot(&body, api, false);
            assert_eq!(result["findings"], json!([]));
            assert!(!result.to_string().contains("private-"));
        }
    }

    #[test]
    fn bounds_scan_and_output_but_finds_errors_after_normal_entry_limit() {
        let mut messages = vec![json!({"role":"user","content":"private-text"}); 1000];
        messages[20]["content"] = Value::Null;
        let result = snapshot(&json!({"messages":messages}), Api::Chat, true);
        assert_eq!(result["findings"][0]["path"], "messages[20].content");
        assert_eq!(result["visited_items"], MAX_VISITS);
        assert_eq!(result["truncated"], true);
        assert!(serde_json::to_vec(&result).unwrap().len() <= MAX_BYTES);
    }
}
