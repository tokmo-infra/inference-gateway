use serde_json::{Value, json};
use tokmo_gateway::{
    backends::prepare,
    config::Binding,
    media,
    protocol::{
        Api,
        stream::{Projector, encode_event},
        tools::{self, ToolStream},
    },
    transport::budget::Budget,
};

#[test]
fn terminal_contract_does_not_depend_on_backend() {
    for native in [false, true] {
        for (ty, status, valid) in [
            ("response.completed", "in_progress", false),
            ("response.completed", "completed", true),
            ("response.incomplete", "incomplete", true),
        ] {
            let mut p = Projector::new(Api::Responses, native, !native, true);
            let value = json!({"type":ty,"response":{"id":"resp_a","object":"response","output":[],"status":status,"usage":{"input_tokens":12,"output_tokens":2,"total_tokens":14,"input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}}});
            let bytes = encode_event(ty, &value);
            assert_eq!(p.feed(&bytes, true).is_ok(), valid);
        }
        let mut p = Projector::new(Api::Chat, native, !native, true);
        let event = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"},{"index":1,"delta":{"content":"pending"},"finish_reason":null}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2,"prompt_tokens_details":{"cached_tokens":0}}});
        p.feed(&encode_event("", &event), false).unwrap();
        assert!(p.feed(b"data: [DONE]\n\n", true).is_err());
    }
}

#[test]
fn truncated_shell_discards_placeholder_without_fabricating_an_action() {
    let mut body = json!({"input":"hello","tools":[{"type":"local_shell"}]});
    let mut stream = ToolStream::new(tools::prepare(&mut body).unwrap().0.unwrap());
    let added = json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc1","name":body["tools"][0]["name"],"arguments":"","call_id":"c1"}});
    assert!(
        stream
            .feed(&encode_event("response.output_item.added", &added), false)
            .unwrap()
            .is_empty()
    );
    let end = json!({"type":"response.incomplete","response":{"status":"incomplete","output":[],"incomplete_details":{"reason":"max_output_tokens"}}});
    let out = String::from_utf8(
        stream
            .feed(&encode_event("response.incomplete", &end), true)
            .unwrap(),
    )
    .unwrap();
    assert!(
        out.contains("max_output_tokens")
            && !out.contains("local_shell")
            && !out.contains("function_call")
    );
}

async fn wire(
    model: &str,
    api: Api,
    policy: Value,
    mut body: Value,
) -> Result<Value, tokmo_gateway::error::ApiError> {
    let (target, profile) = match model {
        "deepseek-v4.1-flash-1214" => ("dynamo-contract", "performance-default-v1"),
        "glm-5.3-flash" => ("legacy", "official-first-v1"),
        _ => ("router-contract", "official-first-v1"),
    };
    let binding: Binding = serde_json::from_value(json!({
        "profile":profile,"version":"1","namespace":"test","endpoints":[api.endpoint()],
        "media_owner":"backend","target":target,"router_media_disabled":true,"parameter_policy":policy
    })).unwrap();
    let media = media::Adapter::new(false, false, "", false).unwrap();
    prepare::request(
        &mut body,
        model,
        api,
        &binding,
        "test",
        &[0; 32],
        &media,
        false,
        &mut Budget::new(1 << 20).reservation(),
    )
    .await?;
    Ok(body)
}

#[test]
fn invalid_sampling_rules_reject_the_snapshot_before_dispatch() {
    let valid = |rule: Value| {
        let parsed = serde_json::from_value::<Binding>(json!({
            "target":"dynamo-contract", "measured_usage":true, "namespace":"test",
            "profile":"performance-default-v1", "version":"1", "endpoints":["chat/completions"],
            "parameter_policy":{"sampling":rule}
        }));
        parsed.is_ok_and(|binding| binding.validate("deepseek-v4.1-flash-1214").is_ok())
    };
    assert!(valid(
        json!({"temperature":{"default":0},"top_k":{"force":-1}})
    ));
    for rule in [
        json!({"temperature":{"default":0.3,"force":0.6}}),
        json!({"top_p":{"force":0}}),
        json!({"min_p":{"default":1.1}}),
        json!({"model":"preserve"}),
        json!({"seed":{"default":0.5}}),
        json!({"top_k":{"default":4294967295_u64}}),
        json!({"top_k":{"force":false}}),
        json!({"repetition_penalty":{"force":0}}),
    ] {
        assert!(!valid(rule.clone()), "accepted {rule}");
    }
}

#[tokio::test]
async fn sampling_policy_wins_over_model_defaults_and_respects_protocols() {
    let policy = json!({"sampling":{
        "temperature":{"default":0.4}, "top_k":{"default":40}, "top_p":{"force":0.7},
        "min_p":{"force":0.1}, "presence_penalty":{"default":0.2},
        "frequency_penalty":{"force":-0.5}, "repetition_penalty":{"force":1.2},
        "seed":{"default":9007199254740993_i64}
    }});
    for model in ["deepseek-v4.1-flash-1214", "kimi-k3.1-pro", "glm-5.3-flash"] {
        for api in [Api::Chat, Api::Responses, Api::Messages] {
            let mut body = json!({"input":"hi","messages":[{"role":"user","content":"hi"}]});
            let defaults = wire(model, api, policy.clone(), body.clone())
                .await
                .unwrap();
            assert_eq!(defaults["temperature"], 0.4);
            assert_eq!(defaults["top_k"].as_i64(), Some(40));
            assert_eq!(defaults["top_p"], 0.7);
            if api == Api::Messages {
                for key in [
                    "seed",
                    "min_p",
                    "frequency_penalty",
                    "presence_penalty",
                    "repetition_penalty",
                ] {
                    assert!(defaults.get(key).is_none(), "{key} leaked to Messages");
                }
            } else {
                assert_eq!(defaults["seed"].as_i64(), Some(9007199254740993));
                assert_eq!(defaults["min_p"], 0.1);
                assert_eq!(defaults["frequency_penalty"], -0.5);
                assert_eq!(defaults["presence_penalty"], 0.2);
                assert_eq!(defaults["repetition_penalty"], 1.2);
                body["presence_penalty"] = json!(-1);
            }
            body["temperature"] = json!(0);
            body["top_k"] = json!(5);
            body["top_p"] = json!("discarded");
            let explicit = wire(model, api, policy.clone(), body).await.unwrap();
            assert_eq!(explicit["temperature"], 0);
            assert_eq!(explicit["top_k"].as_i64(), Some(5));
            assert_eq!(explicit["top_p"], 0.7);
            if api != Api::Messages {
                assert_eq!(explicit["presence_penalty"], -1);
            }
        }
    }
    let count = wire(
        "kimi-k3.1-pro",
        Api::CountTokens,
        policy.clone(),
        json!({"messages":[]}),
    )
    .await
    .unwrap();
    assert_eq!(
        count,
        wire(
            "kimi-k3.1-pro",
            Api::CountTokens,
            json!({}),
            json!({"messages":[]})
        )
        .await
        .unwrap()
    );
    for bad in [
        json!(1.5),
        json!(true),
        json!([]),
        json!(-2),
        json!(4294967295_u64),
    ] {
        let err = wire("future", Api::Chat, policy.clone(), json!({"top_k":bad}))
            .await
            .unwrap_err();
        assert_eq!(err.status, 400);
    }
}

#[tokio::test]
async fn model_defaults_and_explicit_overrides_across_protocols() {
    for (api, ptr) in [
        (Api::Chat, "/reasoning_effort"),
        (Api::Responses, "/reasoning/effort"),
        (Api::Messages, "/output_config/effort"),
    ] {
        let mut body = json!({"temperature":0.2,"top_p":0.3,"input":"hi","messages":[{"role":"user","content":"hi"}],"reasoning":{},"output_config":{}});
        if api == Api::Chat {
            body["reasoning_effort"] = json!("none");
        } else {
            body[if api == Api::Responses {
                "reasoning"
            } else {
                "output_config"
            }]["effort"] = json!("none");
        }
        let glm = "glm-5.3-flash";
        let before = wire(glm, api, json!({}), body.clone()).await.unwrap();
        assert_eq!(before.pointer(ptr).unwrap(), "low");
        let after = wire(glm, api, json!({"none_effort":"high"}), body.clone())
            .await
            .unwrap();
        assert_eq!(after["chat_template_kwargs"]["reasoning_effort"], "high");
        let err = wire(glm, api, json!({"none_effort":"reject"}), body.clone())
            .await
            .unwrap_err();
        assert_eq!(err.status, 400);
        *body.pointer_mut(ptr).unwrap() = json!("mystery");
        let kimi = "kimi-k3.1-pro";
        let before = wire(kimi, api, json!({}), body.clone()).await.unwrap();
        assert_eq!(before["temperature"], 1.0);
        assert_eq!(before["top_p"], 0.95);
        assert_eq!(before.pointer(ptr).unwrap(), "max");
        let after=wire(kimi,api,json!({"sampling":{"temperature":"preserve","top_p":{"force":0.8}},"unsupported_effort":"low"}),body.clone()).await.unwrap();
        assert_eq!(after["temperature"], 0.2);
        assert_eq!(after["top_p"], 0.8);
        assert_eq!(after.pointer(ptr).unwrap(), "low");
    }
}
