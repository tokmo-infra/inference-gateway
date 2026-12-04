//! Copy next to gateway_contract_http.rs in the pinned Dynamo checkout.
//! Run with SHIM_DYNAMO_WIRE set to the output of dynamo_wire_fixture.py.

#[allow(dead_code)]
#[path = "common/http_harness.rs"]
mod http_harness;
#[path = "common/ports.rs"]
mod ports;
#[allow(dead_code)]
#[path = "common/scripted_chat_engine.rs"]
mod scripted_chat_engine;

use dynamo_llm::protocols::Annotated;
use http_harness::{HarnessService, MODEL};
use serde_json::{Value, json};

#[tokio::test]
async fn shim_payload_reaches_dynamo_engine_on_three_protocols() {
    let path = std::env::var("SHIM_DYNAMO_WIRE").expect("Shim fixture path");
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let path = case["path"].as_str().unwrap();
        let mut body = case["body"].clone();
        body["model"] = json!(MODEL);
        let frame = |choices, usage| {
            Annotated::from_data(
                serde_json::from_value(json!({
                    "id": "chatcmpl-shim", "object": "chat.completion.chunk", "created": 1,
                    "model": MODEL, "choices": choices, "usage": usage,
                }))
                .unwrap(),
            )
        };
        let svc = HarnessService::start([vec![
            frame(json!([{"index": 0, "delta": {"role": "assistant", "content": "ok"}, "finish_reason": null}]), Value::Null),
            frame(json!([{"index": 0, "delta": {}, "finish_reason": "stop"}]), Value::Null),
            frame(json!([]), json!({"prompt_tokens": 10, "completion_tokens": 2,
                "total_tokens": 12, "prompt_tokens_details": {"cached_tokens": 3}})),
        ]]).await;
        let mut request = svc
            .client
            .post(format!("{}{path}", svc.base_url))
            .json(&body);
        for (name, value) in case["headers"].as_object().unwrap() {
            request = request.header(name.as_str(), value.as_str().unwrap());
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let raw = response.text().await.unwrap();
        assert!(status.is_success(), "{path}: {status} {raw}");
        let seen = svc.engine.take_requests().await;
        assert_eq!(seen.len(), 1);
        let nvext = seen[0].nvext.as_ref().unwrap();
        assert_eq!(nvext.require_measured_usage, Some(true));
        assert_eq!(
            nvext.cache_salt.as_deref(),
            case["headers"]["X-Tenant-ID"].as_str()
        );
        assert_eq!(seen[0].inner.temperature, Some(1.0));
        let wire = serde_json::to_string(&seen[0].inner.messages).unwrap();
        assert!(
            wire.contains("data:image/jpeg;base64,"),
            "missing converted media on {path}"
        );
        svc.shutdown().await;
    }
}
