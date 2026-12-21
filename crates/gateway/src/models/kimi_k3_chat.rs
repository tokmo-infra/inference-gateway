//! Standalone K3 native Chat dialect, independent of the K3.1 Router policy.
use crate::config::{Binding, Target};
use crate::error::{ApiError, invalid};
use serde_json::{Map, Value, json};

pub const PROFILE: &str = "kimi-k3-legacy-chat-v1";
#[cfg(test)]
const MODEL: &str = "kimi-k3";

pub fn selected(model: &str, binding: &Binding) -> bool {
    binding.contract(model).adapter == super::Adapter::LegacyChat
        && binding.profile == PROFILE
        && binding.target == Target::Legacy
        && binding.id.as_deref() == Some(model)
        && binding.model_family.as_deref() == Some("generic")
}

fn grade(value: &Value) -> &'static str {
    match value.as_str().map(str::to_ascii_lowercase).as_deref() {
        Some("none") => "none",
        Some("minimal" | "low") => "low",
        Some("medium" | "high") => "high",
        // xhigh and max are legacy inputs; other explicit values use the highest native grade.
        _ => "max",
    }
}

pub fn apply(body: &mut Map<String, Value>) -> Result<(), ApiError> {
    let thinking = body.get("thinking").filter(|v| v.is_object());
    let disabled = thinking.is_some_and(|v| v["type"] == "disabled");
    let consume_thinking = thinking.is_some();
    let top = body.get("reasoning_effort").map(grade);
    let kwargs = body.get("chat_template_kwargs");
    let nested = kwargs.and_then(|v| v.get("thinking_effort")).map(grade);
    let off = disabled
        || top == Some("none")
        || nested == Some("none")
        || kwargs.is_some_and(|v| v["thinking"] == false || v["enable_thinking"] == false);
    if off && kwargs.is_some_and(|v| !v.is_object()) {
        return invalid(
            "chat_template_kwargs",
            "Expected an object for the thinking switch.",
        );
    }
    if consume_thinking {
        body.remove("thinking");
    }
    if off {
        body.remove("reasoning_effort");
        let kwargs = body
            .entry("chat_template_kwargs")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .unwrap();
        kwargs.remove("enable_thinking");
        kwargs.remove("thinking_effort");
        kwargs.insert("thinking".into(), json!(false));
    } else {
        let target = top.unwrap_or("high");
        // Top-level native grades retain their spelling; the old nested mapping always writes the mapped spelling.
        if !body
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case(target))
        {
            body.insert("reasoning_effort".into(), json!(target));
        }
        if let Some(target) = nested {
            body.get_mut("chat_template_kwargs").unwrap()["thinking_effort"] = json!(target);
        }
    }
    body.entry("temperature").or_insert(json!(1.0));
    body.entry("top_p").or_insert(json!(0.95));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Rules;

    fn wire(mut body: Value) -> Value {
        apply(body.as_object_mut().unwrap()).unwrap();
        body
    }

    #[test]
    fn legacy_inputs_and_explicit_unknowns() {
        assert_eq!(
            wire(json!({})),
            json!({"reasoning_effort":"high","temperature":1.0,"top_p":0.95})
        );
        for (input, expected) in [
            ("low", "low"),
            ("minimal", "low"),
            ("medium", "high"),
            ("high", "high"),
            ("xhigh", "max"),
            ("max", "max"),
            ("new-grade", "max"),
            ("", "max"),
        ] {
            assert_eq!(
                wire(json!({"reasoning_effort":input}))["reasoning_effort"],
                expected
            );
            assert_eq!(
                wire(json!({"chat_template_kwargs":{"thinking_effort":input}}))["chat_template_kwargs"]
                    ["thinking_effort"],
                expected
            );
        }
        for v in [Value::Null, json!(true), json!(1), json!([]), json!({})] {
            assert_eq!(
                wire(json!({"reasoning_effort":v}))["reasoning_effort"],
                "max"
            );
        }
        let out = wire(
            json!({"chat_template_kwargs":{"enable_thinking":true,"thinking_effort":"NONE","keep":1},"reasoning_effort":"future","top_p":0.33,"temperature":0}),
        );
        assert_eq!(
            out,
            json!({"chat_template_kwargs":{"thinking":false,"keep":1},"top_p":0.33,"temperature":0})
        );
    }

    #[test]
    fn reserved_profile_cannot_claim_another_model_target_or_api() {
        let binding = json!({"id":MODEL,"profile":PROFILE,"model_family":"generic","version":"test","namespace":"test", "target":"legacy","endpoints":["chat/completions"]});
        let accepts = |model: &str, b: Value, aliases: Value| {
            let r: Rules = serde_json::from_value(json!({"backend_bindings":{(model):b},"model_routes":{(model):"http://127.0.0.1:1"},"model_alias":aliases})).unwrap();
            r.validate().is_ok()
        };
        assert!(accepts(MODEL, binding.clone(), json!({})));
        for other in ["kimi-k3.1-pro", "kimi-k3-test", "glm-5.3"] {
            assert!(!accepts(other, binding.clone(), json!({})));
            assert!(!accepts(MODEL, binding.clone(), json!({(other):MODEL})));
            assert!(!accepts(MODEL, binding.clone(), json!({(MODEL):other})));
        }
        for (key, val) in [
            ("id", json!("other")),
            ("model_family", json!("kimi")),
            ("target", json!("router-contract")),
            ("endpoints", json!(["chat/completions", "responses"])),
            ("endpoints", json!(["messages"])),
        ] {
            let mut b = binding.clone();
            b[key] = val;
            assert!(!accepts(MODEL, b, json!({})), "{key}");
        }
        let mut opaque: Binding = serde_json::from_value(binding).unwrap();
        opaque.profile = "other-native".into();
        assert!(!selected(MODEL, &opaque));
    }
}
