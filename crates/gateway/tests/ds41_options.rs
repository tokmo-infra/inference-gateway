use std::{sync::Arc, time::Duration};

use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::post};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, mpsc},
    task::JoinHandle,
};
use tokmo_gateway::{
    config::Rules,
    media,
    transport::{
        self, App, Inflight,
        budget::Budget,
        listener::{LimitedListener, Peer},
    },
};

const MODEL: &str = "deepseek-v4.1-flash-1017";

async fn origin(
    State(seen): State<mpsc::UnboundedSender<Value>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    seen.send(body.clone()).unwrap();
    let usage = json!({"prompt_tokens":10,"completion_tokens":1,"total_tokens":11,
        "prompt_tokens_details":{"cached_tokens":3}});
    if body["stream"] == true {
        let frame = json!({"id":"chatcmpl-fixture","object":"chat.completion.chunk",
            "model":body["model"],"created":1,"choices":[{"index":0,"delta":{"content":"OK"},
            "finish_reason":"stop"}],"usage":usage});
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {frame}\n\ndata: [DONE]\n\n"),
        )
    } else {
        let msg = json!({"id":"chatcmpl-fixture","object":"chat.completion",
            "model":body["model"],"created":1,"choices":[{"index":0,"message":{"role":"assistant",
            "content":"OK"},"finish_reason":"stop"}],"usage":usage});
        (
            [(header::CONTENT_TYPE, "application/json")],
            msg.to_string(),
        )
    }
}

async fn serve(router: Router) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (
        url,
        tokio::spawn(async move {
            axum::serve(
                LimitedListener::new(listener, 16),
                router.into_make_service_with_connect_info::<Peer>(),
            )
            .await
            .unwrap()
        }),
    )
}

#[tokio::test]
async fn deployed_binding_handles_chat_options_and_rejects_templates_before_history() {
    let (sent, mut upstream) = mpsc::unbounded_channel();
    let (origin_url, origin_task) = serve(
        Router::new()
            .route("/v1/chat/completions", post(origin))
            .route("/v1/responses", post(responses_origin))
            .with_state(sent),
    )
    .await;
    const LATEST: &str = "deepseek-v4.1-flash-1214";
    let mut config = json!({"model_alias":{"deepseek-v4.1-flash":MODEL,"deepseek-4.1-flash":MODEL},
        "model_routes":{MODEL:origin_url, LATEST:origin_url}, "backend_bindings":{MODEL:{"target":"dynamo-contract",
        "profile":"performance-default-v1", "version":"20261205-t01", "namespace":"ds41-test",
        "endpoints":["chat/completions","responses"],"responses_history":"shim","measured_usage":true}}});
    config["backend_bindings"][LATEST] = config["backend_bindings"][MODEL].clone();
    config["backend_bindings"][LATEST]["namespace"] = json!("ds41-1214-test");
    config["backend_bindings"][LATEST]["version"] = json!("20261214-t01");
    let (client, url, shim_task) = start_test_shim(config).await;

    for stream in [false, true] {
        let mut body = json!({"model": "deepseek-v4.1-flash", "stream": stream,
            "messages":[{"role":"user","content":"Reply OK."}],
            "max_completion_tokens":16384, "prompt_cache_key":"preserved"});
        let chat = format!("{url}/v1/chat/completions");
        let baseline = client
            .post(&chat)
            .json(&body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let baseline_body = baseline.text().await.unwrap();
        let baseline_wire = upstream.try_recv().unwrap();
        assert_eq!(baseline_wire["model"], MODEL);
        assert_eq!(baseline_wire["prompt_cache_key"], "preserved");
        assert!(baseline_body.contains("\"prompt_cache_hit_tokens\":3"));
        assert_eq!(baseline_body.contains("[DONE]"), stream);

        let mut adaptive = body.clone();
        adaptive["thinking"] = json!({"type":"adaptive"});
        let response = client.post(&chat).json(&adaptive).send().await.unwrap()
            .error_for_status().unwrap().text().await.unwrap();
        let wire = upstream.try_recv().unwrap();
        assert_eq!(wire["chat_template_kwargs"]["enable_thinking"], true);
        assert!(wire.get("thinking").is_none());
        assert_eq!(response.contains("[DONE]"), stream);

        for model in [MODEL, LATEST] {
            for (extra, grade, enabled) in [
                (
                    json!({"reasoning":{"effort":"none"},"reasoning_effort":"high"}),
                    "high",
                    true,
                ),
                (json!({"reasoning_effort":"none"}), "none", false),
                (
                    json!({"reasoning":{"effort":"high"},"reasoning_effort":"none"}),
                    "none",
                    false,
                ),
                (
                    json!({"thinking":{"type":"adaptive","display":"summarized"},"output_config":{"effort":"high"}}),
                    "high",
                    true,
                ),
                (
                    json!({"thinking":{"type":"enabled"},"reasoning_effort":"high","thinking_budget":0}),
                    "high",
                    true,
                ),
                (
                    json!({"reasoning":{"effort":"max","enabled":true},"thinking_budget":128}),
                    "high",
                    true,
                ),
                (
                    json!({"reasoning":{"enabled":false},"reasoning_effort":"high"}),
                    "none",
                    false,
                ),
                (
                    json!({"reasoning":{"effort":"none","enabled":false},"reasoning_effort":"none"}),
                    "none",
                    false,
                ),
                (
                    json!({"output_config":{"effort":"medium"},"reasoning_effort":"high"}),
                    "high",
                    true,
                ),
            ] {
                let mut req = body.clone();
                req["model"] = json!(model);
                req.as_object_mut()
                    .unwrap()
                    .extend(extra.as_object().unwrap().clone());
                let reply = client
                    .post(&chat)
                    .json(&req)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                assert_eq!(reply.contains("[DONE]"), stream);
                let wire = upstream.try_recv().unwrap();
                for key in ["output_config", "reasoning", "thinking_budget"] {
                    assert!(wire.get(key).is_none());
                }
                assert_eq!(wire["chat_template_kwargs"]["enable_thinking"], enabled);
                assert_eq!(wire["reasoning_effort"].as_str(), enabled.then_some(grade));
                assert_eq!(
                    wire.get("thinking_token_budget"),
                    extra.get("thinking_budget")
                );
                assert_eq!(wire["prompt_cache_key"], "preserved");
            }
        }
        for (extra, field, code) in [
            (
                json!({"output_config":{"effort":"low"},"reasoning_effort":"high"}),
                "output_config.effort",
                "conflicting_parameters",
            ),
            (
                json!({"reasoning":{"enabled":false},"thinking":{"type":"enabled"}}),
                "reasoning.enabled",
                "conflicting_parameters",
            ),
            (
                json!({"thinking_budget":0,"thinking_token_budget":3}),
                "thinking_budget",
                "conflicting_parameters",
            ),
            (
                json!({"thinking_budget":-1}),
                "thinking_budget",
                "invalid_value",
            ),
            (
                json!({"output_config":{"format":{"type":"json_schema"}}}),
                "output_config.format",
                "unsupported_parameter",
            ),
            (
                json!({"reasoning":{"exclude":true}}),
                "reasoning.exclude",
                "unsupported_parameter",
            ),
        ] {
            let mut req = body.clone();
            req.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let result = client.post(&chat).json(&req).send().await.unwrap();
            assert_eq!(result.status(), 400);
            let error = result.json::<Value>().await.unwrap();
            assert_eq!(error["error"]["param"], field);
            assert_eq!(error["error"]["code"], code);
            assert!(upstream.try_recv().is_err());
        }

        for name in ["lookup", "auto", "none", "required"] {
            let mut req = body.clone();
            req["tools"] = json!([{"type":"function","function":{"name":name,"parameters":{"type":"object"}}}]);
            req["tool_choice"] = json!(name);
            client.post(&chat).json(&req).send().await.unwrap().error_for_status().unwrap().text().await.unwrap();
            let choice = upstream.try_recv().unwrap()["tool_choice"].clone();
            if name == "lookup" {
                assert_eq!(choice, json!({"type":"function","function":{"name":"lookup"}}));
            } else {
                assert_eq!(choice, name);
            }
        }

        let mut duplicate = body.clone();
        duplicate["messages"] = json!([{"role":"system","content":"","tools":[{"name":"lookup"}]},
                                      {"role":"user","content":"ok"}]);
        duplicate["tool_choice"] = json!("lookup");
        duplicate["tools"] = json!([{"type":"function","function":{"name":"lookup"}}]);
        let reply = client.post(&chat).json(&duplicate).send().await.unwrap();
        assert_eq!(reply.status(), 400);
        assert_eq!(reply.json::<Value>().await.unwrap()["error"]["param"], "tool_choice");
        assert!(upstream.try_recv().is_err());

        let mut latest = body.clone();
        latest["model"] = json!(LATEST);
        latest["verbosity"] = json!("medium");
        let response = client.post(&chat).json(&latest).send().await.unwrap()
            .error_for_status().unwrap().text().await.unwrap();
        let wire = upstream.try_recv().unwrap();
        assert_eq!(wire["model"], LATEST);
        assert!(wire.get("verbosity").is_none());
        assert!(response.contains(LATEST));
        assert!(!response.contains(MODEL));
        assert_eq!(response.contains("[DONE]"), stream);

        // Both Flash bindings must send exactly the default Chat request
        // for plain text. Keep all other shapes for validation and guidance.
        let schema = json!({"type":"json_schema","json_schema":{
            "name":"record","strict":true,"schema":{"type":"object",
            "properties":{},"additionalProperties":false}}});
        for (model, baseline) in [(MODEL, &baseline_wire), (LATEST, &wire)] {
            let mut nested = body.clone();
            nested["model"] = json!(model);
            nested["reasoning"] = json!({"effort":"none"});
            let reply = client.post(&chat).json(&nested).send().await.unwrap();
            assert_eq!(reply.status(), 200);
            assert_eq!(reply.text().await.unwrap().contains("[DONE]"), stream);
            assert_eq!(&upstream.try_recv().unwrap(), baseline);

            let reply = client
                .post(format!("{url}/v1/responses"))
                .json(&json!({"model":model,"input":"Reply OK.","store":false,
                    "stream":stream,"reasoning":{"effort":"none"}}))
                .send()
                .await
                .unwrap();
            assert_eq!(reply.status(), 200);
            let response = reply.text().await.unwrap();
            assert!(response.contains("\"effort\":\"none\""), "{response}");
            let request = upstream.try_recv().unwrap();
            assert_eq!(request["reasoning"]["effort"], "none");
            assert_eq!(request["chat_template_kwargs"]["enable_thinking"], false);

            for (format, omit) in [
                (json!({"type":"text"}), true),
                (json!({"type":"json_object"}), false),
                (schema.clone(), false),
                (json!({"type":"text","extra":true}), false),
                (json!({"type":"invalid"}), false),
                (Value::Null, false),
            ] {
                let mut request = body.clone();
                request["model"] = json!(model);
                request["response_format"] = format.clone();
                let mut expected = baseline.clone();
                if !omit {
                    expected["response_format"] = format;
                }
                let result = client
                    .post(&chat)
                    .json(&request)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                assert!(result.contains("\"content\":\"OK\""));
                assert_eq!(result.contains("[DONE]"), stream);
                assert_eq!(upstream.try_recv().unwrap(), expected);
            }
        }

        // 021–030 use these five wire values, each in JSON and SSE.
        for (field, value) in [
            ("prompt_cache_retention", json!("in_memory")),
            ("prompt_cache_retention", json!("24h")),
            ("verbosity", json!("high")),
            ("verbosity", json!("low")),
            ("verbosity", json!("medium")),
            ("prompt_cache_retention", Value::Null),
            ("verbosity", Value::Null),
        ] {
            body[field] = value.clone();
            let reply = client
                .post(&chat)
                .json(&body)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let ignored = format!("{field}:ignored");
            assert_eq!(
                reply.headers()["x-shim-applied"]
                    .to_str()
                    .unwrap()
                    .split(',')
                    .any(|tag| tag == ignored),
                !value.is_null()
            );
            assert_eq!(reply.text().await.unwrap(), baseline_body);
            assert_eq!(upstream.try_recv().unwrap(), baseline_wire);
            body.as_object_mut().unwrap().remove(field);
        }

        for (field, value) in [
            ("prompt_cache_retention", json!("twenty_four_hours")),
            ("prompt_cache_retention", json!({"ttl": 86400})),
            ("verbosity", json!("max")),
            ("verbosity", json!(false)),
        ] {
            body[field] = value;
            let reply = client.post(&chat).json(&body).send().await.unwrap();
            assert_eq!(reply.status(), 400);
            let error = reply.json::<Value>().await.unwrap();
            assert_eq!(error["error"]["param"], field);
            assert_eq!(error["error"]["code"], "invalid_value");
            assert!(upstream.try_recv().is_err());
            body.as_object_mut().unwrap().remove(field);
        }

        // 126–127 omit store; a Shim-owned binding without history would
        // otherwise report history_unavailable before diagnosing the template.
        let reply = client
            .post(format!("{url}/v1/responses"))
            .json(&json!({
                "model":"deepseek-4.1-flash", "input":"Reply OK.", "max_output_tokens":16384,
                "stream":stream, "prompt":{"id":"prompt-template-1","version":"1"}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 400);
        let error = reply.json::<Value>().await.unwrap();
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["code"], "unsupported_parameter");
        assert_eq!(error["error"]["param"], "prompt");
        assert!(upstream.try_recv().is_err());
    }
    shim_task.abort();
    origin_task.abort();
}

async fn responses_origin(
    State(seen): State<mpsc::UnboundedSender<Value>>,
    Json(wire): Json<Value>,
) -> impl IntoResponse {
    let stream = wire["stream"] == true;
    seen.send(wire).unwrap();
    let reasoning = json!({"type":"reasoning", "id":"rs_fixture", "summary":[],
        "content":[{"type":"reasoning_text", "text":"fixture thinking carried into the next turn"}]});
    let response = json!({"id":"resp_fixture", "object":"response", "status":"completed", "output":[reasoning.clone()],
        "usage":{"input_tokens":10,"output_tokens":1,"total_tokens":11,"input_tokens_details":{"cached_tokens":3}}});
    if stream {
        let frame = json!({"type":"response.completed", "response":response});
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!(
                "event: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {frame}\n\n",
                json!({"type":"response.output_item.done", "output_index":0, "item":reasoning})
            ),
        )
    } else {
        (
            [(header::CONTENT_TYPE, "application/json")],
            response.to_string(),
        )
    }
}

#[tokio::test]
async fn stored_responses_prompts_are_rendered_only_for_the_verified_tenant() {
    use hmac::{Hmac, Mac};
    use sha2::Digest;
    use tokmo_gateway::protocol::prompt_registry::EdgeIdentity;
    use tokmo_gateway::transport::ingress;

    const SIGNER: [u8; 32] = [29; 32];
    fn proof(tenant: &str) -> String {
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&SIGNER).unwrap();
        mac.update(b"shim-history-tenant/v1\0");
        mac.update(tenant.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    let (sent, mut upstream) = mpsc::unbounded_channel();
    let (origin_url, origin_task) = serve(
        Router::new()
            .route("/v1/responses", post(responses_origin))
            .with_state(sent),
    )
    .await;
    let config = json!({"model_alias":{"deepseek-4.1-flash":MODEL},
    "model_routes":{MODEL:origin_url}, "backend_bindings":{MODEL:{"target":"dynamo-contract",
    "profile":"performance-default-v1", "version":"20261205-t01", "namespace":"ds41-test",
    "endpoints":["responses"],"responses_history":"shim","measured_usage":true}},
    "responses_prompt_registry":[
        {"tenant_kind":"signed-edge","tenant":"fixture-a","id":"pmpt_fixture","version":"1",
         "instructions":"Version one: {{city}}"},
        {"tenant_kind":"signed-edge","tenant":"fixture-a","id":"pmpt_fixture","version":"2",
         "default":true,"instructions":"Version two: {{city}}"},
        {"tenant_kind":"ingress-caller","tenant":"account-a","id":"pmpt_fixture","version":"1",
         "default":true,"instructions":"Unified tenant: {{city}}"}
    ]});
    let rules: Rules = serde_json::from_value(config).unwrap();
    rules.validate().unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let new_app = |callers| App {
        moonshot_messages_path: false,
        reasoning_keys: None,
        prompt_edge_identity: Some(EdgeIdentity::from_key(SIGNER.to_vec()).unwrap()),
        tls_callers: None,
        ledger: None,
        node: "test".into(),
        callers,
        failure_log: None,
        failure_log_unavailable: false,
        legacy_cache: None,
        rules: arc_swap::ArcSwap::from_pointee(rules.clone()),
        selected_origin_check: None,
        client: client.clone(),
        media: media::Adapter::new(false, false, "", false).unwrap(),
        history: None,
        history_models: Default::default(),
        tenant: "fixture-a".into(),
        key: vec![7; 32],
        body_budget: Budget::new(1 << 20),
        stream_budget: Budget::new(1 << 20),
        inflight: Inflight::new(4),
        cpu: Arc::new(Semaphore::new(2)),
        metrics: Default::default(),
        workers: 2,
        rules_path: Default::default(),
        bandwidth: None,
    };
    let (url, shim_task) = serve(transport::router(Arc::new(new_app(None)))).await;
    let request = |stream| {
        json!({"model":"deepseek-4.1-flash", "input":"Keep this input.", "store":false,
        "stream":stream, "prompt":{"id":"pmpt_fixture", "variables":{"city":"杭州"}}})
    };
    for stream in [false, true] {
        let mut body = request(stream);
        if !stream {
            body["prompt"]["version"] = json!("1");
        }
        let reply = client
            .post(format!("{url}/v1/responses"))
            .header("x-shim-history-tenant", "fixture-a")
            .header("x-shim-history-proof", proof("fixture-a"))
            .json(&body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let data = reply.text().await.unwrap();
        assert_eq!(data.contains("event: response.completed"), stream);
        let wire = upstream.try_recv().unwrap();
        assert_eq!(
            wire["instructions"],
            if stream {
                "Version two: 杭州"
            } else {
                "Version one: 杭州"
            }
        );
        assert_eq!(wire["input"], "Keep this input.");
        assert!(wire.get("prompt").is_none());
    }
    let mut errors = Vec::new();
    for (tenant, sig) in [
        ("fixture-a", proof("fixture-b")),
        ("fixture-b", proof("fixture-b")),
        ("fixture-a", String::new()),
    ] {
        let reply = client
            .post(format!("{url}/v1/responses"))
            .header("x-tenant-id", "fixture-a")
            .header("x-shim-history-tenant", tenant)
            .header("x-shim-history-proof", sig)
            .json(&request(false))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 400);
        errors.push(reply.json::<Value>().await.unwrap()["error"].clone());
        assert!(upstream.try_recv().is_err());
    }
    assert!(
        errors
            .iter()
            .all(|e| e == &errors[0] && e["param"] == "prompt.id")
    );
    for (key, value) in [
        ("background", json!(true)),
        ("input", json!([{"type":"item_reference","id":"msg_private"}])),
    ] {
        let mut body = request(false);
        body[key] = value;
        let response = client
            .post(format!("{url}/v1/responses"))
            .header("x-shim-history-tenant", "fixture-a")
            .header("x-shim-history-proof", proof("fixture-a"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(response.status().is_client_error());
        assert!(upstream.try_recv().is_err());
    }
    shim_task.abort();

    let mut config = tempfile::NamedTempFile::new().unwrap();
    let caller = |key: &str| {
        json!({"key_sha256":[hex::encode(sha2::Sha256::digest(key.as_bytes()))],
        "src_cidrs":["127.0.0.1/32"], "models":[MODEL]})
    };
    serde_json::to_writer(
        config.as_file_mut(),
        &json!({"callers":{
            "account-a":caller("key-a"), "account-b":caller("key-b")
        }}),
    )
    .unwrap();
    let registry = ingress::Registry::load(config.path(), None, false).unwrap();
    let (url, shim_task) = serve(transport::router(Arc::new(new_app(Some(
        arc_swap::ArcSwap::from_pointee(registry),
    )))))
    .await;
    let endpoint = format!("{url}/v1/responses");
    let reply = client
        .post(&endpoint)
        .bearer_auth("key-a")
        .json(&request(false))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(reply.json::<Value>().await.unwrap()["status"], "completed");
    let wire = upstream.try_recv().unwrap();
    assert_eq!(wire["instructions"], "Unified tenant: 杭州");
    assert!(wire.get("prompt").is_none());
    let reply = client
        .post(&endpoint)
        .bearer_auth("key-b")
        .header("x-tenant-id", "account-a")
        .header("x-shim-history-tenant", "fixture-a")
        .header("x-shim-history-proof", proof("fixture-a"))
        .json(&request(false))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 400);
    assert_eq!(reply.json::<Value>().await.unwrap()["error"], errors[0]);
    assert!(upstream.try_recv().is_err());
    shim_task.abort();
    origin_task.abort();
}

#[tokio::test]
async fn encrypted_reasoning_round_trips_without_storing_the_turn() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use hmac::{Hmac, Mac};
    use tokmo_gateway::protocol::prompt_registry::EdgeIdentity;
    use tokmo_gateway::protocol::reasoning_tokens::Keys;

    const SIGNER: [u8; 32] = [29; 32];
    fn proof(tenant: &str) -> String {
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&SIGNER).unwrap();
        mac.update(b"shim-history-tenant/v1\0");
        mac.update(tenant.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("keys.json");
    std::fs::write(
        &path,
        json!({"active":"prod.1", "keys":{"prod.1":URL_SAFE_NO_PAD.encode([43;32])},
        "callers":["signed-edge:alpha", "signed-edge:beta"]})
        .to_string(),
    )
    .unwrap();
    let keys = Arc::new(Keys::load(&path).unwrap());
    let (sent, mut upstream) = mpsc::unbounded_channel();
    let (origin_url, origin_task) = serve(
        Router::new()
            .route("/v1/responses", post(responses_origin))
            .with_state(sent),
    )
    .await;
    let mut config = json!({"model_alias":{"deepseek-4.1-flash":MODEL},
    "model_routes":{MODEL:origin_url}, "backend_bindings":{MODEL:{"target":"dynamo-contract",
    "profile":"performance-default-v1", "version":"20261205-t01", "namespace":"ds41-test",
    "endpoints":["responses"],"responses_history":"shim","measured_usage":true}},
    "responses_prompt_registry":[
        {"tenant_kind":"signed-edge","tenant":"fixture-a","id":"pmpt_fixture","version":"1",
         "instructions":"Version one: {{city}}"},
        {"tenant_kind":"signed-edge","tenant":"fixture-a","id":"pmpt_fixture","version":"2",
         "default":true,"instructions":"Version two: {{city}}"},
        {"tenant_kind":"ingress-caller","tenant":"account-a","id":"pmpt_fixture","version":"1",
         "default":true,"instructions":"Unified tenant: {{city}}"}
    ]});
    // Same signed caller and upstream, but an independent public model and binding.
    let mut ported = config["backend_bindings"][MODEL].clone();
    ported["profile"] = json!("independent");
    // No model-specific opt-in. An explicit false blocks both directions.
    let mut blocked = ported.clone();
    blocked["responses_encrypted_reasoning"] = json!(false);
    config["backend_bindings"]["blocked"] = blocked;
    config["model_routes"]["blocked"] = config["model_routes"][MODEL].clone();
    ported["responses_echo_controls"] = json!(true);
    config["backend_bindings"]["ported"] = ported;
    config["model_routes"]["ported"] = config["model_routes"][MODEL].clone();
    let rules: Rules = serde_json::from_value(config).unwrap();
    rules.validate().unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let new_app = |callers| App {
        moonshot_messages_path: false,
        reasoning_keys: Some(arc_swap::ArcSwap::from(keys)),
        prompt_edge_identity: Some(EdgeIdentity::from_key(SIGNER.to_vec()).unwrap()),
        tls_callers: None,
        ledger: None,
        node: "test".into(),
        callers,
        failure_log: None,
        failure_log_unavailable: false,
        legacy_cache: None,
        rules: arc_swap::ArcSwap::from_pointee(rules.clone()),
        selected_origin_check: None,
        client: client.clone(),
        media: media::Adapter::new(false, false, "", false).unwrap(),
        history: None,
        history_models: Default::default(),
        tenant: "fixture-a".into(),
        key: vec![7; 32],
        body_budget: Budget::new(1 << 20),
        stream_budget: Budget::new(1 << 20),
        inflight: Inflight::new(4),
        cpu: Arc::new(Semaphore::new(2)),
        metrics: Default::default(),
        workers: 2,
        rules_path: Default::default(),
        bandwidth: None,
    };
    let app = Arc::new(new_app(None));
    let counters = app.metrics.reasoning.clone();
    let (url, shim_task) = serve(transport::router(app)).await;
    let endpoint = format!("{url}/v1/responses");
    let post = |tenant: &str, body: Value| {
        client
            .post(&endpoint)
            .header("x-shim-history-tenant", tenant)
            .header("x-shim-history-proof", proof(tenant))
            .json(&body)
    };
    let foreign = json!({"type":"reasoning", "summary":[],
        "encrypted_content":"c07d19a2-04dc-43c4-8def-90a1bc341204-0"});
    for body in [
        json!({"model":"blocked","input":"first","include":["reasoning.encrypted_content"]}),
        json!({"model":"blocked","store":false,"input":[{"type":"reasoning","id":"item","encrypted_content":"shim-r1.invalid"}]}),
        json!({"model":"blocked","input":[foreign,{"role":"user","content":"next"}]}),
    ] {
        let reply = post("alpha", body).send().await.unwrap();
        assert_eq!(reply.status(), 400);
        assert!(reply.text().await.unwrap().contains("disabled on this model"));
    }
    assert!(upstream.try_recv().is_err());
    for (model, stream) in [
        ("deepseek-4.1-flash", false),
        ("deepseek-4.1-flash", true),
        ("ported", false),
        ("ported", true),
    ] {
        let reply = post(
            "alpha",
            json!({"model":model,
            "temperature":0.42, "top_p":0.82, "reasoning":{"effort":"medium"}, "input":"initial turn", "stream":stream, "include":["reasoning.encrypted_content"]}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
        let response = if stream {
            let sse = reply.text().await.unwrap();
            let frames: Vec<Value> = sse
                .lines()
                .filter_map(|l| l.strip_prefix("data: "))
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();
            let terminal = &frames
                .iter()
                .find(|e| e["type"] == "response.completed")
                .unwrap()["response"];
            let done = &frames
                .iter()
                .find(|e| e["type"] == "response.output_item.done")
                .unwrap()["item"];
            assert_eq!(
                done["encrypted_content"],
                terminal["output"][0]["encrypted_content"]
            );
            terminal.clone()
        } else {
            reply.json::<Value>().await.unwrap()
        };
        let wire = upstream.try_recv().unwrap();
        assert_eq!(wire["store"], false);
        assert_eq!(response["temperature"], 0.42);
        assert_eq!(response["top_p"], 0.82);
        assert_eq!(response["reasoning"]["effort"], "medium");
        let item = &response["output"][0];
        let token = item["encrypted_content"].as_str().unwrap();
        assert!(token.starts_with("shim-r1."));
        assert!(!token.contains("fixture thinking"));
        let mut next = json!({"model":model, "input":[
            {"type":"reasoning", "id":item["id"], "summary":[], "encrypted_content":token},
            {"role":"user", "content":"next turn"}]});
        if stream {
            next["store"] = json!(false);
            next["input"][0].as_object_mut().unwrap().remove("id");
        }
        assert_eq!(
            post("beta", next.clone()).send().await.unwrap().status(),
            400
        );
        let mut cross_model = next.clone();
        cross_model["model"] = json!(if model == "ported" { MODEL } else { "ported" });
        assert_eq!(
            post("alpha", cross_model).send().await.unwrap().status(),
            400
        );
        next["input"][0]["id"] = json!("rs_transplanted");
        assert_eq!(
            post("alpha", next.clone()).send().await.unwrap().status(),
            400
        );
        if stream {
            next["input"][0].as_object_mut().unwrap().remove("id");
        } else {
            next["input"][0]["id"] = item["id"].clone();
        }
        if !stream {
            for (field, value) in [
                ("store", json!(true)),
                ("store", Value::Null),
                ("store", json!("false")),
                ("background", json!(true)),
                ("previous_response_id", json!("resp_other")),
                ("previous_input_messages", json!([])),
            ] {
                let mut invalid = next.clone();
                invalid[field] = value;
                let reply = post("alpha", invalid).send().await.unwrap();
                assert_eq!(reply.status(), 400, "{field}");
                assert_eq!(reply.json::<Value>().await.unwrap()["error"]["param"], field);
            }
        }
        assert!(upstream.try_recv().is_err());
        let second: Value = post("alpha", next)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let second_wire = upstream.try_recv().unwrap();
        assert_eq!(second_wire["store"], false);
        assert_eq!(second_wire["input"][0]["id"], item["id"]);
        assert_eq!(second_wire["input"][0]["content"], item["content"]);
        assert!(second_wire["input"][0].get("encrypted_content").is_none());
        if model == "ported" {
            assert!(second_wire.get("chat_template_kwargs").is_none());
            assert!(second.get("temperature").is_none());
        } else {
            assert_eq!(second_wire["chat_template_kwargs"]["drop_thinking"], false);
        }
        assert!(second["output"][0].get("encrypted_content").is_none());
    }
    // Each SSE item also occurs in response.completed. Count actual seals only.
    let mut metrics = String::new();
    counters.render(&mut metrics);
    assert!(metrics.contains(r#"operation="encrypt",result="success"} 4"#));
    assert!(metrics.contains(r#"operation="decrypt",result="success"} 4"#));
    assert!(metrics.contains(r#"operation="decrypt",result="authentication"} 12"#));
    // Replay across providers retains the visible conversation and tool pairing.
    let visible = json!([
        {"role":"user","content":"check status"},
        {"type":"function_call","name":"status","call_id":"c1","arguments":"{}"},
        {"type":"function_call_output","call_id":"c1","output":"ready"},
        {"role":"assistant","content":"ready"},
        {"role":"user","content":"continue"}
    ]);
    let mut with_id = foreign.clone();
    with_id["id"] = json!("foreign_item");
    with_id["encrypted_content"] = json!("c07d19a2-04dc-43c4-8def-90a1bc341204-12");
    let mut replay = json!({"model":MODEL,"input":[visible[0], foreign, visible[1], visible[2],
        with_id, visible[3], foreign, visible[4]], "stream":true, "store":false,
        "include":["reasoning.encrypted_content"]});
    let reply = post("alpha", replay.clone()).send().await.unwrap().error_for_status().unwrap();
    let sse = reply.text().await.unwrap();
    assert!(sse.contains("response.completed") && sse.contains("shim-r1."));
    let wire = upstream.try_recv().unwrap();
    assert_eq!(wire["input"], visible);
    assert_eq!(wire["store"], false);
    assert!(wire["chat_template_kwargs"]["drop_thinking"].is_null());
    let mut stats = String::new();
    counters.render(&mut stats);
    assert!(stats.contains(r#"operation="replay",result="foreign_skipped"} 3"#));
    replay["store"] = json!(true);
    assert_eq!(post("alpha", replay).send().await.unwrap().status(), 400);
    let empty = post("alpha", json!({"model":MODEL,"input":[foreign]})).send().await.unwrap();
    assert_eq!(empty.status(), 400);
    assert_eq!(empty.json::<Value>().await.unwrap()["error"]["param"], "input");
    assert!(upstream.try_recv().is_err());
    let passive = json!([
        {"type":"computer_call", "call_id":"c1", "status":"completed", "action":{"type":"screenshot"}},
        {"type":"computer_call_output", "call_id":"c1", "output":{"type":"computer_screenshot", "image_url":"data:image/png;base64,AAAA"}},
        {"type":"tool_search_call", "call_id":"s1", "execution":"client", "arguments":{}},
        {"type":"tool_search_output", "call_id":"s1", "execution":"client", "tools":[{"type":"function", "name":"rt_fixture", "parameters":{"type":"object"}}]},
        {"type":"web_search_call", "id":"w1", "action":{"type":"search","queries":["test"]}}
    ]);
    post(
        "alpha",
        json!({"model":"deepseek-4.1-flash", "store":false, "input":passive}),
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    assert_eq!(upstream.try_recv().unwrap()["input"], passive);
    for choice in [
        json!({"type":"function", "name":"rt_fixture"}),
        json!({"type":"allowed_tools", "mode":"required", "tools":[{"type":"function", "name":"rt_fixture"}]}),
    ] {
        post("alpha", json!({"model":"deepseek-4.1-flash", "store":false, "input":passive, "tool_choice":choice}))
            .send().await.unwrap().error_for_status().unwrap();
        assert_eq!(upstream.try_recv().unwrap()["tool_choice"], choice);
    }
    let denied = post(
        "alpha",
        json!({"model":"deepseek-4.1-flash", "store":true,
        "input":"shared history forbidden", "include":["reasoning.encrypted_content"]}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(denied.status(), 400);
    assert_eq!(
        denied.json::<Value>().await.unwrap()["error"]["param"],
        "store"
    );
    assert!(upstream.try_recv().is_err());
    shim_task.abort();
    origin_task.abort();
}

async fn start_test_shim(config: Value) -> (reqwest::Client, String, JoinHandle<()>) {
    let rules: Rules = serde_json::from_value(config).unwrap();
    rules.validate().unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let (url, shim_task) = serve(transport::router(Arc::new(App {
        moonshot_messages_path: false,
        reasoning_keys: None,
        prompt_edge_identity: None,
        tls_callers: None,
        ledger: None,
        node: "test".into(),
        callers: None,
        failure_log: None,
        failure_log_unavailable: false,
        legacy_cache: None,
        rules: arc_swap::ArcSwap::from_pointee(rules),
        selected_origin_check: None,
        client: client.clone(),
        media: media::Adapter::new(false, false, "", false).unwrap(),
        history: None,
        history_models: Default::default(),
        tenant: "test".into(),
        key: vec![7; 32],
        body_budget: Budget::new(1 << 20),
        stream_budget: Budget::new(1 << 20),
        inflight: Inflight::new(4),
        cpu: Arc::new(Semaphore::new(2)),
        metrics: Default::default(),
        workers: 2,
        rules_path: Default::default(),
        bandwidth: None,
    })))
    .await;

    (client, url, shim_task)
}

#[tokio::test]
async fn flash_messages_keeps_public_reasons_for_http_and_streaming_clients() {
    use axum::http::StatusCode;
    const LATEST: &str = "deepseek-v4.1-flash-1214";
    const REASON: &str = "messages[1].content[0].thinking: expected a string";
    const SERDE: &str = "Failed to deserialize the JSON body into the target type: data did not match any variant of untagged enum AnthropicMessageContent at line 1 column 141838";
    let (sent, mut upstream) = mpsc::unbounded_channel();
    let (origin_url, origin_task) = serve(Router::new().route("/v1/messages",
        post(move |Json(body):Json<Value>| async move {
            sent.send(body.clone()).unwrap();
            let err = |m:&str| json!({"type":"error","error":{"type":"invalid_request_error","message":m, "details":"private-origin"}});
            match body["max_tokens"].as_u64().unwrap() {
                11 => (StatusCode::BAD_REQUEST, Json(err(SERDE))).into_response(),
                12 => (StatusCode::UNPROCESSABLE_ENTITY, Json(err(REASON))).into_response(),
                13 => (StatusCode::BAD_REQUEST, Json(err("messages: expected a string input_value=private-origin"))).into_response(),
                _ => ([(header::CONTENT_TYPE, "text/event-stream")],
                    format!("event: error\ndata: {}\n\n",err(REASON))).into_response(),
            }
        })
    )).await;
    let config = json!({"model_routes":{LATEST:origin_url}, "backend_bindings":{LATEST:{
        "target":"dynamo-contract","profile":"performance-default-v1","version":"20261214-t01",
        "namespace":"ds41-1214-test","endpoints":["messages"],"measured_usage":true,
        "deepseek_stateless_compat":true
    }}});
    let (client, url, shim_task) = start_test_shim(config).await;
    let request = |max, stream, signature: Value| {
        client.post(format!("{url}/v1/messages"))
        .json(&json!({"model":LATEST,"max_tokens":max,"stream":stream,"messages":[
            {"role":"user","content":"q"},
            {"role":"assistant","content":[{"type":"thinking","thinking":"x","signature":signature}]},
            {"role":"user","content":"next"}
        ]}))
    };
    for stream in [true, false] {
        let local = request(11, stream, json!(5)).send().await.unwrap();
        assert_eq!(local.status(), 400);
        let id = local.headers()["x-request-id"].to_str().unwrap().to_owned();
        let e: Value = local.json().await.unwrap();
        assert_eq!(e["error"]["request_id"], id);
        assert_eq!(e["error"]["param"], "messages[1].content[0].signature");
        assert!(
            e["error"]["message"]
                .as_str()
                .unwrap()
                .contains("signature")
        );
        assert!(upstream.try_recv().is_err());
        for (max, status) in [(11, 400), (12, 422), (13, 400)] {
            let response = request(max, stream, Value::Null).send().await.unwrap();
            assert_eq!(response.status(), status);
            let id = response.headers()["x-request-id"]
                .to_str()
                .unwrap()
                .to_owned();
            let e: Value = response.json().await.unwrap();
            assert_eq!(
                upstream.try_recv().unwrap()["messages"][1]["content"][0]["signature"],
                ""
            );
            assert_eq!(e["error"]["request_id"], id);
            assert_eq!(e["error"]["type"], "invalid_request_error");
            assert!(!e.to_string().contains("private-origin"));
            if max == 11 {
                assert_eq!(e["error"]["param"], "messages");
                assert_eq!(
                    e["error"]["message"],
                    "Check each message's role, content type and required content block fields."
                );
                assert!(!e.to_string().contains("AnthropicMessageContent"));
            }
            if max == 12 {
                assert_eq!(e["error"]["message"], REASON);
            }
        }
    }
    let response = request(14, true, json!("opaque")).send().await.unwrap();
    let stream = response.text().await.unwrap();
    assert_eq!(
        upstream.try_recv().unwrap()["messages"][1]["content"][0]["signature"],
        "opaque"
    );
    assert!(stream.contains(REASON), "{stream}");
    assert!(!stream.contains("private-origin"));
    shim_task.abort();
    origin_task.abort();
}
