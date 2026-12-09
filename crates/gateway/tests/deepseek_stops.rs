use serde_json::{Value, json};
use tokmo_gateway::{
    backends::prepare,
    config::Binding,
    media::Adapter,
    protocol::{
        Api,
        stream::{Projector, encode_event, project_response},
    },
};

const DS: &str = "deepseek-v4.1-flash-1017";

async fn outbound(model: &str, target: &str, api: Api, measured: bool, stops: Value) -> Value {
    let binding: Binding = serde_json::from_value(json!({
        "target":target,"namespace":"test","profile":"compat-v1","version":"1",
        "endpoints":["messages","chat/completions"],"measured_usage":measured
    }))
    .unwrap();
    let mut body = json!({"messages":[{"role":"user","content":"test"}],"max_tokens":16,
        "nvext":{"extra_fields":["engine_data"],"require_measured_usage":false},
        "cache_salt":"client-salt"});
    if !stops.is_null() {
        body[if api == Api::Messages {
            "stop_sequences"
        } else {
            "stop"
        }] = stops;
    }
    prepare::request(
        &mut body,
        model,
        api,
        &binding,
        "test",
        &[0; 32],
        &Adapter::new(false, false, "", false).unwrap(),
        false,
        &mut tokmo_gateway::transport::budget::Budget::new(1024 * 1024).reservation(),
    )
    .await
    .unwrap();
    body
}

#[tokio::test]
async fn requests_only_the_trusted_deepseek_messages_stop_metadata() {
    let stops = json!(["first", "匹配"]);
    for measured in [true, false] {
        let body = outbound(
            DS,
            "dynamo-contract",
            Api::Messages,
            measured,
            stops.clone(),
        )
        .await;
        assert_eq!(body["stop_sequences"], stops);
        assert_eq!(body["nvext"]["extra_fields"], json!(["stop_reason"]));
        assert!(body.get("cache_salt").is_none());
        assert_eq!(
            body["nvext"].get("require_measured_usage"),
            measured.then_some(&Value::Bool(true))
        );
    }
    for (model, target, api, stops) in [
        (DS, "dynamo-contract", Api::Messages, Value::Null),
        (DS, "dynamo-contract", Api::Messages, json!([])),
        (DS, "dynamo-contract", Api::Chat, stops.clone()),
        ("other", "dynamo-contract", Api::Messages, stops.clone()),
        (DS, "router-contract", Api::Messages, stops.clone()),
    ] {
        let body = outbound(model, target, api, true, stops).await;
        assert_ne!(body["nvext"]["extra_fields"], json!(["stop_reason"]));
        if target == "dynamo-contract" {
            assert_eq!(body["nvext"], json!({"require_measured_usage": true}));
        }
    }
}

#[test]
fn public_json_and_sse_report_only_the_backend_confirmed_delimiter() {
    let usage = json!({"input_tokens":12,"output_tokens":3,"cache_read_input_tokens":5});
    for (reason, wire_stop, public_stop) in [
        ("stop_sequence", Some("匹配"), Some("匹配")),
        ("end_turn", None, None),
        ("max_tokens", None, None),
        ("stop_sequence", None, None), // claimed match without the delimiter
    ] {
        let fields = if let Some(delimiter) = wire_stop {
            json!({"stop_reason":reason,"stop_sequence":delimiter})
        } else {
            json!({"stop_reason":reason})
        };
        let mut response = fields.clone();
        response["usage"] = usage.clone();
        let one = project_response(&mut response, Api::Messages, true);
        let mut projector = Projector::new(Api::Messages, false, true, false);
        let start = encode_event(
            "message_start",
            &json!({"type":"message_start","message":{"usage":usage}}),
        );
        let delta = encode_event(
            "message_delta",
            &json!({"type":"message_delta","delta":fields}),
        );
        let end = encode_event("message_stop", &json!({"type":"message_stop"}));
        let two = projector.feed(&[start, delta, end].concat(), true);
        if reason == "stop_sequence" && wire_stop.is_none() {
            assert!(one.is_err());
            assert!(two.is_err());
            continue;
        }
        one.unwrap();
        let text = String::from_utf8(two.unwrap()).unwrap();
        let event = text
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str::<Value>(data).unwrap())
            .find(|event| event["type"] == "message_delta")
            .unwrap();
        for value in [&response, &event["delta"]] {
            assert_eq!(value["stop_reason"], reason);
            assert_eq!(value["stop_sequence"], json!(public_stop));
        }
    }
}
