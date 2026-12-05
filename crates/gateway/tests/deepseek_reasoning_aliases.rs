use serde_json::json;
use tokmo_gateway::{models::deepseek, protocol::Api};

#[test]
fn returned_reasoning_aliases_roundtrip_without_losing_content() {
    for (alias, canonical, expected) in [
        (json!("thought"), json!("thought"), json!("thought")),
        (json!("thought"), json!(null), json!("thought")),
        (json!(null), json!("thought"), json!("thought")),
        (json!(null), json!(null), json!(null)),
    ] {
        let tool=json!({"id":"call-original","function":{"name":"lookup","arguments":"{\"reasoning\":7}"}});
        let mut body=json!({"messages":[{"role":"assistant","reasoning":alias,"reasoning_content":canonical,"tool_calls":[tool]}]});
        deepseek::normalize_reasoning_alias(&mut body,Api::Chat).unwrap();
        assert_eq!(body["messages"][0]["reasoning_content"],expected);
        assert!(!body["messages"][0].as_object().unwrap().contains_key("reasoning"));
        assert_eq!(body["messages"][0]["tool_calls"][0],tool);
    }
}

#[test]
fn conflicting_reasoning_aliases_are_rejected() {
    let mut body=json!({"messages":[{"role":"assistant","reasoning":"first","reasoning_content":"different"}]});
    let error=deepseek::normalize_reasoning_alias(&mut body,Api::Chat).unwrap_err();
    assert_eq!(error.status,400);
    assert_eq!(error.param.as_deref(),Some("messages[0].reasoning"));
}
