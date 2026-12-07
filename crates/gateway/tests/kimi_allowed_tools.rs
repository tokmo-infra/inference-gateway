use serde_json::{Value, json};
use tokmo_gateway::{models::kimi, protocol::Api};

fn body(mode: &str) -> Value {
    json!({"tools":[
        {"type":"function","function":{"name":"ping","parameters":{"type":"object"}}},
        {"type":"function","function":{"name":"weather","description":"Keep this","parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}}],
        "tool_choice":{"type":"allowed_tools","allowed_tools":{"mode":mode,"tools":[{"type":"function","function":{"name":"weather"}}]}}})
}

#[test]
fn allowed_tools_selects_declared_schema_and_preserves_mode() {
    for mode in ["auto", "required"] {
        let mut value = body(mode);
        let wanted = value["tools"][1].clone();
        let labels = kimi::apply(&mut value, Api::Chat, None).unwrap();
        assert_eq!(value["tools"], json!([wanted]));
        assert_eq!(value["tool_choice"], mode);
        assert!(
            labels
                .iter()
                .any(|s| s == "tool_choice:allowed_tools->subset")
        );
    }
}

#[test]
fn invalid_allowed_tools_cannot_expand_tool_access() {
    for bad in [
        json!({"mode":"none","tools":[]}),
        json!({"mode":"auto","tools":[]}),
        json!({"mode":"auto","tools":[{"type":"function","function":{"name":"unknown"}}]}),
        json!({"mode":"auto","tools":[{"type":"web_search"}]}),
        json!({"mode":"required","tools":[{"type":"function","function":{"name":"weather"}},{"type":"function","function":{"name":"weather"}}]}),
    ] {
        let mut value = body("auto");
        value["tool_choice"]["allowed_tools"] = bad;
        assert_eq!(
            kimi::apply(&mut value, Api::Chat, None)
                .unwrap_err()
                .param
                .as_deref(),
            Some("tool_choice.allowed_tools")
        );
    }
    let mut value = body("auto");
    let duplicate = value["tools"][1].clone();
    value["tools"].as_array_mut().unwrap().push(duplicate);
    assert!(kimi::apply(&mut value, Api::Chat, None).is_err());
}
