use serde_json::{Value, json};
use tokmo_gateway::{
    models::kimi,
    protocol::{
        Api,
        stream::{Projector, encode_event},
    },
};

#[test]
fn native_projection_preserves_user_data_usage_and_incomplete_terminal() {
    let response = json!({"id":"resp-test", "status":"incomplete", "tool_choice":"none",
        "usage":{"input_tokens":12,"output_tokens":3,"total_tokens":15},
        "incomplete_details":{"reason":"max_output_tokens"},
        "output":[{"type":"function_call","arguments":"{\"store\":true,\"tool_choice\":\"none\"}"}],
        "metadata":{"store":true,"tool_choice":"none"}});
    let event = json!({"type":"response.incomplete","response":response});
    let wire = encode_event("response.incomplete", &event);
    for enabled in [false, true] {
        let mut projector = Projector::new(Api::Responses, true, false, false);
        if enabled {
            projector.response_metadata = kimi::stateless_response_metadata();
        }
        let mut output = Vec::new();
        for part in wire.chunks(7) {
            output.extend(projector.feed(part, false).unwrap());
        }
        output.extend(projector.feed(&[], true).unwrap());
        let raw = String::from_utf8(output).unwrap();
        let parsed: Value =
            serde_json::from_str(raw.lines().find_map(|s| s.strip_prefix("data: ")).unwrap())
                .unwrap();
        let actual = &parsed["response"];
        assert_eq!(actual["usage"], response["usage"]);
        assert_eq!(actual["output"], response["output"]);
        assert_eq!(actual["metadata"], response["metadata"]);
        assert_eq!(actual["incomplete_details"], response["incomplete_details"]);
        assert_eq!(actual["status"], "incomplete");
        if enabled {
            assert_eq!(actual["tool_choice"], "auto");
            assert_eq!(actual["store"], false);
            assert_eq!(actual["background"], false);
            assert!(actual["previous_response_id"].is_null());
            assert!(actual["conversation"].is_null());
        } else {
            assert_eq!(*actual, response);
        }
    }
}
