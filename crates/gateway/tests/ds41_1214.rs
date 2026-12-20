use http::{HeaderMap, HeaderValue};
use serde_json::json;
use tokmo_gateway::{
    backends::{BindingScope, bind_scoped},
    config::Rules,
    models::Family,
};
const OLD: &str = "deepseek-v4.1-flash-1017";
const NEW: &str = "deepseek-v4.1-flash-1214";

#[test]
fn isolate_ds41_deployments_without_changing_defaults() {
    let binding = |version: &str, ns: &str| {
        json!({
            "target": "dynamo-contract", "profile": "performance-default-v1",
            "version": version, "namespace": ns, "measured_usage": true,
            "session_affinity_header": "X-Session-ID",
            "endpoints": ["chat/completions","responses","messages"],
            "responses_history": "shim", "deepseek_stateless_compat": true,
            "responses_optional_hosted_text": true, "media_owner": "worker",
            "media_inputs": {
                "chat/completions": {"image_inline":true,"image_url":true},
                "responses": {"image_inline":true,"image_url":true},
                "messages": {"image_inline":true,"image_url":true}
            }
        })
    };
    let mut rules: Rules = serde_json::from_value(json!({
        "model_alias": {"deepseek-v4.1-flash": OLD, "deepseek-4.1-flash": OLD},
        "model_routes": {OLD:"http://127.0.0.1:30117", NEW:"http://127.0.0.1:31214"},
        "backend_bindings": {OLD:binding("20261205-t01", "old"),
                             NEW:binding("20261214-t01", "new")}
    }))
    .unwrap();
    rules.validate().unwrap();
    assert_eq!(rules.resolve("deepseek-v4.1-flash"), OLD);
    assert_eq!(rules.resolve("Deepseek-4.1-Flash"), OLD);
    assert_eq!(rules.resolve(NEW), NEW);
    assert_eq!(rules.route(OLD, "s", ""), "http://127.0.0.1:30117");
    assert_eq!(rules.route(NEW, "s", ""), "http://127.0.0.1:31214");
    assert_eq!(Family::resolve(NEW, None), Family::DeepSeek);
    assert_eq!(
        Family::resolve("deepseek-v4.1-flash-other", None),
        Family::Generic
    );
    let mut h = HeaderMap::new();
    h.insert("x-session-id", HeaderValue::from_static("same"));
    let scope = BindingScope::new("test", &[1; 32]);
    let old = bind_scoped(&rules.backend_bindings[OLD], OLD, scope, "r", &h).unwrap();
    let new = bind_scoped(&rules.backend_bindings[NEW], NEW, scope, "r", &h).unwrap();
    assert_ne!(old.session, new.session);
    assert_ne!(old.scope, new.scope);
    assert_ne!(old.headers["x-tenant-id"], new.headers["x-tenant-id"]);
    rules.backend_bindings.get_mut(NEW).unwrap().version = "20261205-t01".into();
    assert!(rules.validate().is_err());
}

#[tokio::test]
async fn only_1214_messages_normalizes_nullable_assistant_thinking_signatures() {
    use tokmo_gateway::{
        backends::prepare, config::Binding, media::Adapter, protocol::Api,
        transport::budget::Budget,
    };
    let media = Adapter::new(false, false, "", false).unwrap();
    for (model, version, api, changed) in [
        (NEW, "20261214-t01", Api::Messages, true),
        (OLD, "20261205-t01", Api::Messages, false),
        (NEW, "20261214-t01", Api::Chat, false),
    ] {
        let binding: Binding = serde_json::from_value(json!({
            "target":"dynamo-contract", "profile":"performance-default-v1", "version":version,
            "namespace":"test", "endpoints":["messages","chat/completions"],
            "deepseek_stateless_compat":true, "measured_usage":true
        }))
        .unwrap();
        let messages = json!([
            {"role":"user","content":"question"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"one"},
                {"type":"thinking","thinking":"two","signature":"existing"},
                {"type":"thinking","thinking":"three","signature":""},
                {"type":"tool_use","name":"f","id":"t","input":{"type":"thinking","thinking":"nested"}}
            ]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]},
            {"role":"assistant","content":[{"type":"thinking","thinking":"four","signature":null}]},
            {"role":"user","content":"continue"}
        ]);
        let mut body =
            json!({"model":model, "messages":messages, "max_tokens":262144, "stream":true});
        let mut expected = messages;
        if changed {
            for index in [1, 3] {
                expected[index]["content"][0]["signature"] = json!("");
            }
        }
        for run in 0..2 {
            let labels = prepare::request(
                &mut body,
                model,
                api,
                &binding,
                "test",
                &[7; 32],
                &media,
                false,
                &mut Budget::new(1 << 20).reservation(),
            )
            .await
            .unwrap();
            assert_eq!(body["messages"], expected);
            assert_eq!(
                labels.iter().any(|s| s == "thinking:empty-signature"),
                changed && run == 0
            );
        }
    }
}

#[tokio::test]
async fn flash_messages_only_omits_explicit_top_level_stream_null() {
    use tokmo_gateway::{
        backends::prepare, config::Binding, media::Adapter, protocol::Api,
        transport::budget::Budget,
    };
    let media = Adapter::new(false, false, "", false).unwrap();
    for (model, version) in [
        (OLD, "20261205"),
        (OLD, "20261205-t01"),
        (NEW, "20261214-t01"),
    ] {
        let binding: Binding = serde_json::from_value(json!({
            "target":"dynamo-contract", "profile":"performance-default-v1", "version":version,
            "namespace":"test", "endpoints":["messages","chat/completions"],
            "deepseek_stateless_compat":true, "measured_usage":true
        }))
        .unwrap();
        for (api, input, expected) in [
            (Api::Messages, None, None),
            (Api::Messages, Some(json!(null)), None),
            (Api::Messages, Some(json!(false)), Some(json!(false))),
            (Api::Messages, Some(json!(true)), Some(json!(true))),
            (Api::Messages, Some(json!("false")), Some(json!("false"))),
            (Api::Chat, Some(json!(null)), Some(json!(null))),
        ] {
            let mut body = json!({"model":model, "max_tokens":16, "messages":[
                {"role":"user","content":"question"},
                {"role":"assistant","content":[{"type":"tool_use","name":"f","id":"t","input":{"stream":null}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}
            ]});
            if let Some(value) = input {
                body["stream"] = value;
            }
            prepare::request(
                &mut body,
                model,
                api,
                &binding,
                "test",
                &[7; 32],
                &media,
                false,
                &mut Budget::new(1 << 20).reservation(),
            )
            .await
            .unwrap();
            assert_eq!(body.get("stream"), expected.as_ref(), "{model} {api:?}");
            assert_eq!(
                body["messages"][1]["content"][0]["input"],
                json!({"stream":null})
            );
        }
    }
}
