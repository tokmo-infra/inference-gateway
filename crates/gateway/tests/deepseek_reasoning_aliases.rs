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

#[test]
fn tools_and_formats_keep_defaults_until_reasoning_is_requested() {
    use tokmo_gateway::models::deepseek_controls;
    for api in [Api::Chat, Api::Messages, Api::Responses] {
        let tools = json!([{"type":"function", "function":{"name":"ping", "parameters":{"type":"object"}}}]);
        let mut body = json!({"model":"deepseek-v4.1-flash-1017", "tools":tools});
        let mut with_summary = body.clone();
        if api == Api::Messages {
            body["output_config"] = json!({"format":{"type":"json_schema", "schema":{"type":"object"}}});
        }
        let label = deepseek_controls::apply(&mut body, api).unwrap();
        assert_eq!(label, "deepseek-performance-default");
        assert_eq!(body["temperature"], 0.1);
        assert_eq!(body["top_p"].as_f64(), Some(1.0));
        assert_eq!(body["tools"], tools);
        if api == Api::Responses {
            with_summary["reasoning"] = json!({"summary":"auto"});
            let label = deepseek_controls::apply(&mut with_summary, api).unwrap();
            assert_eq!(label, "deepseek-explicit-official");
            assert_eq!(with_summary["chat_template_kwargs"]["enable_thinking"], true);
            assert_eq!(with_summary["tools"], tools);
        }
    }
}
