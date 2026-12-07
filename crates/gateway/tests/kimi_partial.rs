use serde_json::json;
use tokmo_gateway::{models::kimi, protocol::Api};

#[test]
fn partial_keeps_history_and_uses_real_continuation() {
    let history = json!({"role":"assistant","content":"prior turn"});
    let tools = json!([{"type":"function","function":{"name":"weather"}}]);
    let mut body = json!({"messages":[history.clone(),{"role":"assistant","partial":true,
        "name":"kimi","content":[{"type":"text","text":"尊敬的"},{"type":"text","text":"用户，"}]}],"tools":tools});
    kimi::apply(&mut body, Api::Chat, None).unwrap();
    assert_eq!(body["messages"][0], history);
    assert_eq!(body["messages"][1]["content"], "尊敬的用户，");
    assert_eq!(body["tools"], tools);
    assert_eq!(body["tool_choice"], "none");
    assert_eq!(body["continue_final_message"], true);
    assert_eq!(body["add_generation_prompt"], false);
    assert_eq!(body["echo"], false);
}

#[test]
fn partial_rejects_invalid_roles_positions_and_content() {
    for messages in [
        json!([{"role":"user","partial":true,"content":"x"}]),
        json!([{"role":"assistant","partial":true,"content":"x"},{"role":"user","content":"y"}]),
        json!([{"role":"assistant","partial":"true","content":"x"}]),
        json!([{"role":"assistant","partial":true,"content":[{"type":"image_url","image_url":"x"}]}]),
    ] {
        let mut body = json!({"messages":messages});
        assert!(kimi::apply(&mut body, Api::Chat, None).is_err());
    }
}
