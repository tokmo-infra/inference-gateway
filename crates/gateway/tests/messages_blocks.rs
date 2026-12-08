use serde_json::{Value, json};
use tokmo_gateway::protocol::{
    Api,
    stream::{Projector, encode_event},
};

fn event(kind: &str, index: u64) -> Value {
    match kind {
        "start" => {
            json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":format!("tool_{index}"),"name":"weather","input":{}}})
        }
        "delta" => {
            json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":format!("{{\"city\":\"城市{index}\"}}")}})
        }
        _ => json!({"type":"content_block_stop","index":index}),
    }
}
fn feed(p: &mut Projector, value: &Value) -> Vec<u8> {
    p.feed(&encode_event(value["type"].as_str().unwrap(), value), false)
        .unwrap()
}
fn start(p: &mut Projector) -> Vec<u8> {
    feed(
        p,
        &json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":0,"cache_read_input_tokens":0}}}),
    )
}

#[test]
fn overlapping_tools_keep_one_open_block_and_exact_arguments() {
    for native in [false, true] {
        let mut p = Projector::new(Api::Messages, native, false, false);
        let mut output = start(&mut p);
        output.extend(feed(&mut p, &event("start", 0)));
        output.extend(feed(&mut p, &event("delta", 0)));
        assert!(feed(&mut p, &event("start", 1)).is_empty());
        assert!(feed(&mut p, &event("delta", 1)).is_empty());
        assert!(feed(&mut p, &event("stop", 1)).is_empty());
        assert!(p.buffered() > 0);
        output.extend(feed(&mut p, &event("stop", 0)));
        assert_eq!(p.buffered(), 0);
        output.extend(feed(&mut p,&json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":10,"output_tokens":4,"cache_read_input_tokens":0}})));
        output.extend(feed(&mut p, &json!({"type":"message_stop"})));
        p.feed(&[], true).unwrap();
        let values: Vec<Value> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(
            &values[1..7],
            &[
                event("start", 0),
                event("delta", 0),
                event("stop", 0),
                event("start", 1),
                event("delta", 1),
                event("stop", 1)
            ]
        );
    }
}

#[test]
fn waiting_blocks_keep_sse_ids_and_are_bounded() {
    let mut p = Projector::new(Api::Messages, true, false, false);
    start(&mut p);
    feed(&mut p, &event("start", 0));
    let mut wire = b"id: queued-block\nretry: 500\n".to_vec();
    wire.extend(encode_event("content_block_start", &event("start", 1)));
    assert!(p.feed(&wire, false).unwrap().is_empty());
    let output = feed(&mut p, &event("stop", 0));
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("id: queued-block\nretry: 500\nevent: content_block_start")
    );
    p.max_bytes = 500;
    feed(&mut p, &event("start", 2));
    let large =
        json!({"type":"content_block_delta","index":2,"delta":{"partial_json":"x".repeat(150)}});
    assert!(
        p.feed(&encode_event("content_block_delta", &large), false)
            .unwrap()
            .is_empty()
    );
    assert!(
        p.feed(&encode_event("content_block_delta", &large), false)
            .is_err()
    );
}

#[test]
fn incomplete_blocks_never_become_successful_message_stop() {
    let mut p = Projector::new(Api::Messages, true, false, false);
    start(&mut p);
    feed(&mut p, &event("start", 0));
    let stop = json!({"type":"message_stop"});
    assert!(p.feed(&encode_event("message_stop", &stop), false).is_err());
}
