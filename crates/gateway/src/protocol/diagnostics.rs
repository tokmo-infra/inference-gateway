//! Only fixed public field paths can leave the backend's structured diagnostics.
use crate::protocol::Api;
use serde_json::{Value, json};
static SCHEMAS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("diagnostic_fields.json")).unwrap()
});
// Public top-level names can also identify an option sent to the wrong API.
pub(super) fn known_root(name: &str) -> bool {
    name.len() <= 64 && [Api::Chat, Api::Responses, Api::Messages]
        .iter().any(|api| SCHEMAS[api.endpoint()].get(name).is_some())
}

fn checked(parts: &[Value], mut schema: &Value) -> Option<String> {
    if parts.is_empty() || parts.len() > 12 {
        return None;
    }
    let mut path = String::new();
    for part in parts {
        if let Some(n) = part.as_u64().filter(|v| *v <= 999999) {
            schema = schema.get("[]")?;
            path.push_str(&format!("[{n}]"));
        } else if let Some(s) = part.as_str().filter(|s| valid_field(s)) {
            schema = schema.get(s)?;
            if !path.is_empty() {
                path.push('.')
            }
            path.push_str(s);
        } else {
            return None;
        }
    }
    (path.len() <= 160).then_some(path)
}
fn valid_field(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 160
        && s.bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || i > 0 && b.is_ascii_digit())
}
fn explicit(text: &str, schema: &Value) -> Option<String> {
    if text.is_empty() || text.len() > 160 {
        return None;
    }
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^([a-zA-Z_][a-zA-Z0-9_]*)(.*)$").unwrap());
    static TAIL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"^(?:\.([a-zA-Z_][a-zA-Z0-9_]*)|\.(0|[1-9][0-9]{0,5})|\[(0|[1-9][0-9]{0,5})\])",
        )
        .unwrap()
    });
    let head = RE.captures(text)?;
    let mut parts = vec![json!(&head[1])];
    let mut rest = head.get(2)?.as_str();
    while !rest.is_empty() {
        if parts.len() == 12 {
            return None;
        }
        let token = TAIL.captures(rest)?;
        parts.push(if let Some(field) = token.get(1) {
            json!(field.as_str())
        } else {
            json!(
                token
                    .get(2)
                    .or_else(|| token.get(3))?
                    .as_str()
                    .parse::<u64>()
                    .ok()?
            )
        });
        rest = &rest[token.get(0)?.end()..];
    }
    checked(&parts, schema)?;
    Some(text.into())
}
pub(super) fn public_path(path: &str, api: Api) -> Option<String> {
    explicit(path, &SCHEMAS[api.endpoint()])
}

pub fn parameter(body: &Value, api: Api) -> Option<String> {
    let value = &body["error"]["param"];
    value.as_str().and_then(|v| public_path(v, api)).or_else(|| detail_parameter(body, api))
}

pub(super) fn detail_parameter(body: &Value, api: Api) -> Option<String> {
    let schema = &SCHEMAS[api.endpoint()];
    let details = body["detail"]
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 16)?;
    let mut path = None;
    for item in details {
        let mut loc = item["loc"].as_array()?.as_slice();
        if loc.is_empty() || loc.len() > 13 {
            return None;
        }
        if loc[0] == "body" {
            loc = &loc[1..];
        }
        let candidate = checked(loc, schema)?;
        if path.as_ref().is_some_and(|p| p != &candidate) {
            return None;
        }
        path = Some(candidate);
    }
    path
}
