use http::{HeaderMap, HeaderValue};
use serde_json::{Value, json};
use tokmo_gateway::protocol::{Api, cache_usage::CacheWrites, stream::{Projector, encode_event}};

fn headers(five: &str, hour: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("msh-usage-cache-write-tokens-5m", HeaderValue::from_str(five).unwrap());
    h.insert("msh-usage-cache-write-tokens-1h", HeaderValue::from_str(hour).unwrap());
    h
}

#[test]
fn cache_tiers_preserve_totals_and_fragmented_sse() {
    for (five, hour) in [(2048, 0), (0, 4096), (0, 0), (2048, 4096)] {
        let writes = CacheWrites::from_headers(&headers(&five.to_string(), &hour.to_string())).unwrap();
        let original = json!({"prompt_tokens":8192,"completion_tokens":5,"total_tokens":8197,
            "prompt_tokens_details":{"cached_tokens":1024,"cache_write_tokens":five+hour},
            "completion_tokens_details":{"reasoning_tokens":2}});
        let mut reply = json!({"choices":[],"usage":original});
        writes.project_chat(&mut reply);
        let u = &reply["usage"];
        assert_eq!(u["cache_creation"], json!({"ephemeral_5m_input_tokens":five,"ephemeral_1h_input_tokens":hour}));
        assert_eq!(u["claude_cache_creation_5_m_tokens"], five);
        assert_eq!(u["claude_cache_creation_1_h_tokens"], hour);
        for (k,v) in original.as_object().unwrap() { assert_eq!(&u[k], v); }
        writes.project_chat(&mut reply);
        assert_eq!(reply["usage"]["total_tokens"], 8197);
        let content = json!({"choices":[{"index":0,"delta":{"content":"中文"},"finish_reason":null}]});
        let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
        let wire: Vec<u8> = [content.clone(), end, json!({"choices":[],"usage":original}), json!("[DONE]")]
            .iter().flat_map(|v| encode_event("",v)).collect();
        let mut p = Projector::new(Api::Chat, true, false, true);
        p.cache_writes = Some(writes);
        let mut output = Vec::new();
        for byte in wire { output.extend(p.feed(&[byte], false).unwrap()); }
        output.extend(p.feed(&[], true).unwrap());
        let s = String::from_utf8(output).unwrap();
        let events: Vec<Value> = s.lines().filter_map(|l| l.strip_prefix("data: "))
            .filter(|l| *l != "[DONE]").map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(events[0], content);
        let usage: Vec<_> = events.iter().filter_map(|v| v.get("usage")).collect();
        assert_eq!(usage, vec![&reply["usage"]]);
    }
}

#[test]
fn ambiguous_or_missing_measurements_are_not_zero() {
    assert!(CacheWrites::from_headers(&HeaderMap::new()).is_none());
    for (a,b) in [("-1","0"),("+1","0"),("","0"),("1,2","0"),("0","bad"),
                  ("18446744073709551615","1"),("18446744073709551616","0")] {
        assert!(CacheWrites::from_headers(&headers(a,b)).is_none());
    }
    let mut h = headers("1","0"); h.append("msh-usage-cache-write-tokens-5m", HeaderValue::from_static("1"));
    assert!(CacheWrites::from_headers(&h).is_none());
    h.remove("msh-usage-cache-write-tokens-5m");
    assert!(CacheWrites::from_headers(&h).is_none());
}

#[test]
fn no_usage_content_errors_or_mismatched_totals_are_preserved() {
    let writes = CacheWrites::from_headers(&headers("2048","0")).unwrap();
    for mut v in [json!({"choices":[]}), json!({"usage":null}),
        json!({"usage":{"prompt_tokens_details":{"cache_write_tokens":0}}}),
        json!({"usage":{"prompt_tokens_details":{"cache_write_tokens":true}}}),
        json!({"error":{"message":"oops"},"usage":{"prompt_tokens_details":{"cache_write_tokens":2048}}}),
        json!({"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"{\"usage\":{}}"}}]}}]})] {
        let before=v.clone(); writes.project_chat(&mut v); assert_eq!(v,before);
    }
}
