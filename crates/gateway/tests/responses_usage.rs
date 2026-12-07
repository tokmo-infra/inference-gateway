use serde_json::{Value, json};
use tokmo_gateway::protocol::{
    Api,
    stream::{Projector, encode_event, project_response},
};

fn usage() -> Value {
    // Tencent round 1 issue 13: backend-only per-turn arrays reach the wire.
    json!({
        "input_tokens": 10, "output_tokens": 3, "total_tokens": 13,
        "input_tokens_details": {
            "cached_tokens": 4, "cache_write_tokens": 2,
            "input_tokens_per_turn": [], "cached_tokens_per_turn": []
        },
        "output_tokens_details": {
            "reasoning_tokens": 2, "tool_output_tokens": 0,
            "output_tokens_per_turn": [], "tool_output_tokens_per_turn": []
        }
    })
}

fn public_usage() -> Value {
    json!({
        "input_tokens": 10, "output_tokens": 3, "total_tokens": 13,
        "input_tokens_details": {"cached_tokens": 4, "cache_write_tokens": 2},
        "output_tokens_details": {"reasoning_tokens": 2, "tool_output_tokens": 0}
    })
}

fn response() -> Value {
    json!({"id": "resp_fixture", "status": "completed", "usage": usage(),
        "output": [{"type": "function_call", "name": "test", "call_id": "call_test",
            "arguments": "{\"input_tokens_per_turn\":[],\"usage\":{\"cached_tokens_per_turn\":[]}}"}],
        "metadata": {"usage": usage()},
        "tools": [{"type": "function", "name": "test", "parameters": {
            "type": "object", "properties": {"input_tokens_per_turn": {"type": "array"}}}}]})
}

fn decode(wire: &[u8]) -> Vec<Value> {
    std::str::from_utf8(wire)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn responses_json_omits_internal_arrays_and_preserves_measured_counts_and_user_fields() {
    let original = response();
    let mut actual = original.clone();
    project_response(&mut actual, Api::Responses, false).unwrap();
    let mut expected = original;
    expected["usage"] = public_usage();
    assert_eq!(actual, expected);
}

#[test]
fn native_and_measured_streams_clean_every_response_before_terminal_capture() {
    for native in [false, true] {
        for terminal in ["completed", "incomplete", "failed"] {
            let mut projector = Projector::new(Api::Responses, native, false, false);
            for status in ["created", "in_progress", terminal] {
                let mut reply = response();
                reply["status"] = json!(if status == "created" {
                    "in_progress"
                } else {
                    status
                });
                if status == "incomplete" {
                    reply["incomplete_details"] = json!({"reason": "max_output_tokens"});
                }
                let kind = format!("response.{status}");
                let event = json!({"type": kind, "response": reply});
                // Exercise multi-line SSE data and arbitrary UTF-8/CRLF boundaries.
                let pretty = serde_json::to_string_pretty(&event).unwrap();
                let wire = format!(
                    "event: {kind}\r\n{}\r\n",
                    pretty
                        .lines()
                        .map(|line| format!("data: {line}\r\n"))
                        .collect::<String>()
                );
                let mut output = vec![];
                for byte in wire.bytes() {
                    output.extend(projector.feed(&[byte], false).unwrap());
                }
                let actual = &decode(&output)[0]["response"];
                assert_eq!(actual["usage"], public_usage(), "{native}/{status}");
                for key in ["output", "metadata", "tools", "incomplete_details"] {
                    assert_eq!(actual[key], reply[key], "{key}");
                }
            }
            assert!(projector.feed(&[], true).unwrap().is_empty());
            if terminal != "failed" {
                assert_eq!(
                    projector.completed_response.unwrap()["usage"],
                    public_usage()
                );
            } else {
                assert!(projector.failed);
                assert!(projector.completed_response.is_none());
            }
        }
    }
}

#[test]
fn native_optional_usage_is_not_created_or_coerced() {
    for usage in [
        None,
        Some(Value::Null),
        Some(json!({})),
        Some(json!({"input_tokens_details": null, "output_tokens_details": null})),
    ] {
        let mut reply = json!({"status": "completed"});
        if let Some(value) = usage {
            reply["usage"] = value;
        }
        let event = json!({"type": "response.completed", "response": reply});
        let mut projector = Projector::new(Api::Responses, true, false, false);
        let output = projector
            .feed(&encode_event("response.completed", &event), true)
            .unwrap();
        assert_eq!(decode(&output), vec![event]);
    }
}

#[test]
fn measured_counts_are_still_validated() {
    for invalid in [json!(-1), json!(true), json!([]), Value::Null] {
        let mut reply = response();
        reply["usage"]["input_tokens"] = invalid;
        assert!(project_response(&mut reply, Api::Responses, false).is_err());
    }
}

#[test]
fn populated_per_turn_statistics_are_preserved() {
    let mut reply = response();
    reply["usage"]["input_tokens_details"]["input_tokens_per_turn"] = json!([7, 3]);
    reply["usage"]["input_tokens_details"]["cached_tokens_per_turn"] = json!([4, 0]);
    reply["usage"]["output_tokens_details"]["output_tokens_per_turn"] = json!([2, 1]);
    reply["usage"]["output_tokens_details"]["tool_output_tokens_per_turn"] = json!([0, 0]);
    let expected = reply.clone();
    project_response(&mut reply, Api::Responses, false).unwrap();
    assert_eq!(reply, expected);
    for native in [false, true] {
        let mut projector = Projector::new(Api::Responses, native, false, false);
        let event = json!({"type": "response.completed", "response": expected});
        let wire = projector
            .feed(&encode_event("response.completed", &event), true)
            .unwrap();
        assert_eq!(decode(&wire), vec![event]);
    }
}
