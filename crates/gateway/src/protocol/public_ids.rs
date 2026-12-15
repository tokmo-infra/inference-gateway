//! Some PD backends include both worker addresses in X-Request-Id. vLLM
//! echoes that value into public IDs. Only touch protocol-owned fields.
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(crate) fn contains_address(id: &str) -> bool {
    id.contains("___prefill_addr_") || id.contains("___decode_addr_")
}

fn redact(field: Option<&mut Value>) {
    let Some(Value::String(id)) = field else {
        return;
    };
    if !contains_address(id) {
        return;
    }
    let prefix = ["chatcmpl-", "cmpl-", "msg_", "resp_"]
        .into_iter()
        .find(|p| id.starts_with(p))
        .unwrap_or("");
    // Reuse the dispatch UUID on every chunk. A truncated or unfamiliar
    // format still needs a stable opaque ID, never an unvalidated suffix.
    let suffix = id.rsplit('_').next().unwrap_or_default();
    *id = if suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("{prefix}{suffix}")
    } else {
        let digest = Sha256::digest(id.as_bytes());
        format!("{prefix}{}", hex::encode(&digest[..16]))
    };
}

pub(crate) fn project(value: &mut Value) {
    redact(value.get_mut("id"));
    redact(value.get_mut("response_id"));
    for key in ["message", "response"] {
        if let Some(envelope) = value.get_mut(key) {
            redact(envelope.get_mut("id"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{
        Api,
        stream::{Projector, encode_event},
    };
    use serde_json::json;

    const SUFFIX: &str = "abcde0123456789fabcde0123456789f";
    fn legacy() -> String {
        format!("chatcmpl-___prefill_addr_192.0.2.1:80___decode_addr_[2001:db8::1]:81_{SUFFIX}")
    }

    #[test]
    fn projects_only_envelope_ids_preserving_user_and_tool_data() {
        let old = legacy();
        let mut value = json!({"id":old, "choices":[{"message":{"content":old,
            "tool_calls":[{"id":old}]}}], "usage":{"total_tokens":7}});
        let mut expected = value.clone();
        expected["id"] = json!(format!("chatcmpl-{SUFFIX}"));
        project(&mut value);
        assert_eq!(value, expected);
        project(&mut value);
        assert_eq!(value, expected);
        let mut clean = json!({"id":"chatcmpl-existing","message":{"id":"msg_a"}});
        let original = clean.clone();
        project(&mut clean);
        assert_eq!(clean, original);
    }

    #[test]
    fn nested_and_incomplete_ids_never_fall_back_to_addresses() {
        let old = "resp____prefill_addr_host:80___decode_addr_bad_endpoint";
        let mut value = json!({"response_id":old,"response":{"id":old},"message":{"id":legacy()}});
        project(&mut value);
        assert_eq!(value["message"]["id"], format!("chatcmpl-{SUFFIX}"));
        assert_eq!(value["response_id"], value["response"]["id"]);
        let id = value["response_id"].as_str().unwrap();
        assert!(id.starts_with("resp_"));
        assert_eq!(id.len(), 37);
        assert!(!value.to_string().contains("addr_"));
    }

    #[test]
    fn fragmented_chat_sse_keeps_one_id_through_usage_and_done() {
        let mut wire = format!("id: {}\r\nretry: 500\r\n", legacy()).into_bytes();
        for choices in [
            json!([{"index":0,"delta":{"content":"hello"},"finish_reason":null}]),
            json!([{"index":0,"delta":{},"finish_reason":"stop"}]),
            json!([]),
        ] {
            let mut chunk = json!({"id":legacy(),"choices":choices});
            if chunk["choices"] == json!([]) {
                chunk["usage"] = json!({"total_tokens":7});
            }
            wire.extend(encode_event("", &chunk));
        }
        wire.extend(encode_event("", &json!("[DONE]")));
        let mut projector = Projector::new(Api::Chat, true, false, true);
        let mut output = Vec::new();
        for part in wire.chunks(1) {
            output.extend(projector.feed(part, false).unwrap());
        }
        output.extend(projector.feed(&[], true).unwrap());
        let text = String::from_utf8(output).unwrap();
        assert_eq!(text.matches(&format!("chatcmpl-{SUFFIX}")).count(), 3);
        assert!(!text.contains("addr_"));
        assert!(text.contains("retry: 500"));
        assert!(text.contains("hello") && text.contains("total_tokens"));
        assert!(text.ends_with("data: [DONE]\n\n"));
    }
}
