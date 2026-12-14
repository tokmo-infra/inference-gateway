use http::{HeaderMap, HeaderValue};
use serde_json::{Value, json};
use std::io::Read;
use tokmo_gateway::{
    backends,
    config::Rules,
    models,
    protocol::{Api, responses},
};

#[test]
fn policies_match_frozen_python_reference() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/policies.jsonl.gz");
    let mut data = String::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap())
        .read_to_string(&mut data)
        .unwrap();
    let mut count = 0;
    for (index, line) in data.lines().enumerate() {
        let row: Value = serde_json::from_str(line).unwrap();
        let api = Api::from_endpoint(row["api"].as_str().unwrap()).unwrap();
        let mut body = row["body"].clone();
        let result = match row["op"].as_str().unwrap() {
            "ds" => {
                models::deepseek::apply(&mut body, api);
                Ok(vec![])
            }
            "kimi" => models::kimi::apply(&mut body, api, row["stream_usage"].as_bool()),
            "responses" => responses::normalize(&mut body).map(|_| vec![]),
            _ => unreachable!(),
        };
        if let Some(expected) = row.get("error") {
            let error = result.unwrap_err();
            assert_eq!(
                json!({"status":error.status,"code":error.code,"param":error.param,"message":error.message}),
                *expected,
                "reference case {index}: {}",
                row["body"]
            );
        } else {
            let rewrites =
                result.unwrap_or_else(|e| panic!("case {index}: {e:?}; {}", row["body"]));
            assert_eq!(
                body, row["expected"],
                "reference case {index}: {}",
                row["body"]
            );
            if let Some(expected) = row.get("rewrites") {
                assert_eq!(json!(rewrites), *expected, "rewrites {index}");
            }
        }
        count += 1;
    }
    assert!(count > 20_000);
}

#[test]
fn binding_keeps_model_scope_and_rejects_identity_spoofing() {
    let rules: Rules = serde_json::from_value(json!({
        "model_alias":{"DS":"deepseek-v4.1-flash-1017"},
        "model_routes":{"deepseek-v4.1-flash-1017":["http://one:8080","http://two:8080"]},
        "backend_bindings":{"deepseek-v4.1-flash-1017":{"target":"dynamo-contract","profile":"compat-v1",
            "version":"1","namespace":"model-a","endpoints":["chat/completions","responses"],
            "responses_history":"shim","measured_usage":true,"session_affinity_header":"X-Session-ID"}}
    })).unwrap();
    rules.validate().unwrap();
    let model = rules.resolve("dS");
    let binding = &rules.backend_bindings[&model];
    let mut headers = HeaderMap::new();
    headers.insert("x-session-id", HeaderValue::from_static("conversation"));
    headers.insert("x_dynamo_session_id", HeaderValue::from_static("attacker"));
    headers.insert("x-tenant-id", HeaderValue::from_static("attacker"));
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer caller-secret"),
    );
    headers.insert("connection", HeaderValue::from_static("x-private"));
    headers.insert("x-private", HeaderValue::from_static("do-not-forward"));
    let key = b"abcdefghijklmnopqrstuvwxyz012345";
    let bound = backends::bind(binding, &model, "tenant-a", key, "request-a", &headers).unwrap();
    assert!(!bound.headers.contains_key("authorization"));
    assert!(!bound.headers.contains_key("x-private"));
    assert!(!bound.headers.contains_key("x_dynamo_session_id"));
    assert!(!bound.headers.contains_key("x-session-id"));
    assert_eq!(
        bound.headers["x-tenant-id"],
        backends::opaque_id(key, "cache-namespace", &["tenant-a", "model-a"])
    );
    let other = backends::bind(binding, &model, "tenant-b", key, "request-b", &headers).unwrap();
    assert_ne!(bound.session, other.session);
    let same = backends::bind(binding, &model, "tenant-a", key, "other-request", &headers).unwrap();
    assert_eq!(bound.session, same.session);
    headers.append("x-session-id", HeaderValue::from_static("other"));
    assert!(backends::logical_session_key(&headers, Some("X-Session-ID")).is_err());
}

#[test]
fn wire_errors_usage_and_fragmented_streams_match_reference() {
    use tokmo_gateway::protocol::{
        errors,
        stream::{Projector, project_response},
    };
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/wire.jsonl.gz");
    let mut data = String::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap())
        .read_to_string(&mut data)
        .unwrap();
    for (i, line) in data.lines().enumerate() {
        let mut row: Value = serde_json::from_str(line).unwrap();
        let api = Api::from_endpoint(row["api"].as_str().unwrap_or("responses")).unwrap();
        // The frozen Python reference predates the public Messages contract.
        // Only these two HTTP error types differ; compare the full wire body.
        if api == Api::Messages && row["op"] == "error" {
            match row["expected"]["status"].as_u64() {
                Some(413) => row["expected"]["body"]["error"]["type"] = json!("request_too_large"),
                Some(504) => row["expected"]["body"]["error"]["type"] = json!("timeout_error"),
                _ => {}
            }
        }
        let result: Result<Value, String> = match row["op"].as_str().unwrap() {
            "error" => {
                let c = errors::from_body(
                    row["status"].as_u64().unwrap() as u16,
                    row["raw"].as_str().unwrap().as_bytes(),
                );
                Ok(json!({"status":c.error.status,"body":c.error.envelope(api==Api::Messages)}))
            }
            "sanitize" => {
                let mut body = row["body"].clone();
                errors::sanitize_event(&mut body);
                Ok(body)
            }
            "project" => {
                let mut body = row["body"].clone();
                project_response(&mut body, api, row["deepseek"].as_bool().unwrap())
                    .map(|_| body)
                    .map_err(|e| e.to_string())
            }
            "stream" => {
                let mut p = Projector::new(
                    api,
                    row["native"].as_bool().unwrap(),
                    row["deepseek"].as_bool().unwrap(),
                    row["include_usage"].as_bool().unwrap(),
                );
                let wire = row["wire"].as_str().unwrap().as_bytes();
                let fragment = row["fragment"].as_u64().unwrap() as usize;
                let mut output = Vec::new();
                let mut failure = None;
                for chunk in wire.chunks(fragment) {
                    match p.feed(chunk, false) {
                        Ok(data) => output.extend(data),
                        Err(e) => {
                            failure = Some(e.to_string());
                            break;
                        }
                    }
                }
                if failure.is_none() {
                    match p.feed(&[], true) {
                        Ok(data) => output.extend(data),
                        Err(e) => failure = Some(e.to_string()),
                    }
                }
                match failure {
                    Some(e) => Err(e),
                    None => Ok(json!(String::from_utf8(output).unwrap())),
                }
            }
            _ => unreachable!(),
        };
        if row["failed"] == true {
            assert!(result.is_err(), "case {i} unexpectedly passed: {row}");
        } else {
            assert_eq!(
                result.unwrap_or_else(|e| panic!("case {i}: {e}; {row}")),
                row["expected"],
                "wire case {i}: {row}"
            );
        }
    }
}
