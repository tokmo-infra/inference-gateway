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

#[test]
fn forced_tool_intro_waits_for_the_same_measured_start_as_the_tool() {
    let mut p = Projector::new(Api::Messages, false, true, false);
    p.enable_forced_tool_intro();
    for e in [json!({"type":"message_start","message":{"id":"m"}}), event("start",0), event("delta",0), event("stop",0)] {
        assert!(feed(&mut p, &e).is_empty());
    }
    let end=json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":10,"output_tokens":4,"cache_read_input_tokens":0}});
    let mut wire=feed(&mut p,&end);
    wire.extend(feed(&mut p,&json!({"type":"message_stop"})));
    p.feed(&[], true).unwrap();
    let events:Vec<Value>=std::str::from_utf8(&wire).unwrap().lines().filter_map(|s|s.strip_prefix("data: ")).map(|s|serde_json::from_str(s).unwrap()).collect();
    let types:Vec<_>=events.iter().map(|v|v["type"].as_str().unwrap()).collect();
    assert_eq!(types,["message_start","content_block_start","content_block_delta","content_block_stop","content_block_start","content_block_delta","content_block_stop","message_delta","message_stop"]);
    assert_eq!(events[1]["content_block"]["type"],"text");
    assert_eq!(events[4]["content_block"]["name"],"weather");
}

#[test]
fn forced_tool_intro_is_once_before_real_tools_and_preserves_payloads() {
    for (enabled, model_text) in [(false, ""), (true, ""), (true, "I will check.")] {
        let mut p = Projector::new(Api::Messages, false, true, false);
        if enabled {
            p.enable_forced_tool_intro();
        }
        let mut events = vec![
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            event("stop", 0),
        ];
        if !model_text.is_empty() {
            events.extend([json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":model_text}}),event("stop",1)]);
        }
        let n = if model_text.is_empty() { 1 } else { 2 };
        events.extend([event("start",n),event("start",n+1),event("delta",n+1),event("stop",n+1),event("delta",n),event("stop",n),json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":10,"output_tokens":9,"cache_read_input_tokens":0}}),json!({"type":"message_stop"})]);
        let mut wire = start(&mut p);
        for v in events {
            wire.extend(feed(&mut p, &v));
        }
        let wire = String::from_utf8(wire).unwrap();
        let es = wire
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect::<Vec<_>>();
        let texts = es
            .iter()
            .filter_map(|e| e["delta"]["text"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            texts,
            if !model_text.is_empty() {
                vec![model_text]
            } else if enabled {
                vec!["Requesting the weather tool."]
            } else {
                vec![]
            }
        );
        let mut open = None;
        let mut starts = 0;
        let mut tools = 0;
        for e in &es {
            match e["type"].as_str() {
                Some("content_block_start") => {
                    assert!(open.is_none());
                    assert_eq!(e["index"], starts);
                    open = Some(starts);
                    starts += 1;
                    if e["content_block"]["type"] == "tool_use" {
                        assert_eq!(e["content_block"]["id"], format!("tool_{}", n + tools));
                        tools += 1;
                    }
                }
                Some("content_block_delta") => {
                    assert_eq!(e["index"].as_u64(), open);
                    if let Some(s) = e["delta"]["partial_json"].as_str() {
                        assert_eq!(
                            serde_json::from_str::<Value>(s).unwrap()["city"],
                            format!("城市{}", n + tools - 1)
                        );
                    }
                }
                Some("content_block_stop") => {
                    assert_eq!(e["index"].as_u64(), open.take());
                }
                Some("message_delta") => {
                    assert_eq!(e["delta"]["stop_reason"], "tool_use");
                    assert_eq!(e["usage"]["output_tokens"], 9);
                }
                _ => (),
            }
        }
        assert_eq!(tools, 2);
        assert!(open.is_none() && p.terminal);
    }
}
