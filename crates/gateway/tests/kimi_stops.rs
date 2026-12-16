use serde_json::json;
use tokmo_gateway::{models::kimi, protocol::Api};

#[test]
fn kimi_stops_use_utf8_bytes_and_allow_five() {
    for (api, key) in [(Api::Chat, "stop"), (Api::Messages, "stop_sequences")] {
        for value in [json!(["a", "b", "c", "d", "e"]), json!(["🙂".repeat(256)])] {
            let mut body = json!({key: value});
            kimi::apply(&mut body, api, None).unwrap();
            assert_eq!(body[key], value);
        }
        for value in [
            json!(["a", "b", "c", "d", "e", "f"]),
            json!(["x".repeat(1025)]),
            json!(["中".repeat(342)]),
            json!([1]),
        ] {
            let mut body = json!({key: value});
            let error = kimi::apply(&mut body, api, None).unwrap_err();
            assert_eq!(error.status, 400);
            assert_eq!(error.param.as_deref(), Some(key));
        }
    }
    let mut body = json!({"stop": "🙂".repeat(256)});
    kimi::apply(&mut body, Api::Chat, None).unwrap();
    let mut body = json!({"stop": null});
    kimi::apply(&mut body, Api::Chat, None).unwrap();
}
