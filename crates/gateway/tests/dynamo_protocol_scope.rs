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

async fn wire(
    State(tx): State<mpsc::UnboundedSender<Value>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    tx.send(body.clone()).unwrap();
    if body.get("messages").is_some() {
        let call =
            json!({"id":"c1","type":"function","function":{"name":"lookup","arguments":"{}"}});
        let usage = json!({"prompt_tokens":1,"completion_tokens":1,"total_tokens":2,"prompt_tokens_details":{"cached_tokens":0}});
        if body["stream"] == true {
            let mut delta = call;
            delta["index"] = json!(0);
            let a = json!({"choices":[{"index":0,"delta":{"tool_calls":[delta]},"finish_reason":null}]});
            let b = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":usage});
            return (
                [(header::CONTENT_TYPE, "text/event-stream")],
                format!("data: {a}\n\ndata: {b}\n\ndata: [DONE]\n\n"),
            )
                .into_response();
        }
        return Json(json!({"choices":[{"index":0,"message":{"role":"assistant","tool_calls":[call]},"finish_reason":"tool_calls"}],"usage":usage})).into_response();
    }
    Json(json!({"id":"resp_test","object":"response","status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2,"input_tokens_details":{"cached_tokens":0}}})).into_response()
}

#[tokio::test]
async fn generic_dynamo_binding_adapts_protocol_without_inheriting_ds_policy() {
    let (tx, mut seen) = mpsc::unbounded_channel();
    let (origin, backend) = serve(Router::new().fallback(post(wire)).with_state(tx)).await;
    let mut binding = json!({"target":"dynamo-contract","profile":"independent","version":"fixture", "namespace":"fixture","endpoints":["chat/completions","responses"],"responses_history":"shim","measured_usage":true});
    let mut native = binding.clone();
    native["responses_rejects_max_tool_calls"] = json!(false);
    let mut restricted = native.clone();
    restricted["model_family"] = json!("kimi");
    restricted["profile"] = json!("official-first-v1");
    binding["responses_search_history"] = json!(true);
    binding["responses_rejects_max_tool_calls"] = json!(true);
    let rules: Rules = serde_json::from_value(json!({"model_routes":{"ported":origin,"native":origin,"restricted":origin},"backend_bindings":{"ported":binding,"native":native,"restricted":restricted}})).unwrap();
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

    let chat = format!("{url}/v1/chat/completions");
    let legacy = json!({"model":"ported","messages":[{"role":"user","content":"lookup"}],"functions":[{"name":"lookup","parameters":{"type":"object"}}],"function_call":{"name":"lookup"},"verbosity":"low","prompt_cache_retention":"24h"});
    for stream in [false, true] {
        let mut request = legacy.clone();
        request["stream"] = json!(stream);
        request["response_format"] = json!({"type":"text"});
        let reply = client
            .post(&chat)
            .json(&request)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let data = reply.text().await.unwrap();
        let sent = seen.try_recv().unwrap();
        assert_eq!(sent["tools"][0]["function"], request["functions"][0]);
        assert_eq!(
            sent["tool_choice"],
            json!({"type":"function","function":{"name":"lookup"}})
        );
        assert_eq!(sent["parallel_tool_calls"], false);
        assert_eq!(sent["verbosity"], "low");
        assert_eq!(sent["response_format"], request["response_format"]);
        assert_eq!(sent["prompt_cache_retention"], "24h");
        assert!(!data.contains("\"tool_calls\""));
        assert!(data.contains(r#""finish_reason":"function_call""#));
        assert!(data.contains(r#""name":"lookup""#));
        assert_eq!(data.contains("[DONE]"), stream);
    }
    // Translating the request must still go through the selected model's policy.
    let mut named = legacy.clone();
    named["model"] = json!("restricted");
    let reply = client.post(&chat).json(&named).send().await.unwrap();
    assert_eq!(reply.status(), 400);
    assert_eq!(
        reply.json::<Value>().await.unwrap()["error"]["param"],
        "tool_choice"
    );
    for (field, bad) in [
        ("verbosity", json!("max")),
        ("prompt_cache_retention", json!(24)),
    ] {
        let mut request = legacy.clone();
        request[field] = bad;
        let reply = client.post(&chat).json(&request).send().await.unwrap();
        assert_eq!(reply.status(), 400);
        assert_eq!(
            reply.json::<Value>().await.unwrap()["error"]["param"],
            field
        );
    }
    assert_eq!(
        client
            .post(format!("{url}/beta/chat/completions"))
            .json(&legacy)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert!(seen.try_recv().is_err());
    let endpoint = format!("{url}/v1/responses");
    let function = json!({"type":"function","name":"lookup","parameters":{"type":"object"}});
    let mut request = json!({"model":"ported","store":false,"input":"lookup","tools":[function],"max_tool_calls":2});
    for (model, omitted) in [("ported", true), ("native", false)] {
        request["model"] = json!(model);
        client
            .post(&endpoint)
            .json(&request)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let sent = seen.try_recv().unwrap();
        assert_eq!(sent.get("max_tool_calls").is_none(), omitted);
        assert_eq!(sent["tools"], request["tools"]);
    }
    request["input"] = json!([{"type":"tool_search_call","execution":"client","call_id":"s1","arguments":{}},
        {"type":"tool_search_output","execution":"client","call_id":"s1","tools":[{"type":"function","name":"discovered","parameters":{"type":"object"}}]}]);
    request["tool_choice"] = json!({"type":"allowed_tools","mode":"required","tools":[{"type":"function","name":"discovered"}]});
    assert_eq!(
        client
            .post(&endpoint)
            .json(&request)
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    request["model"] = json!("ported");
    client
        .post(&endpoint)
        .json(&request)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let sent = seen.try_recv().unwrap();
    assert_eq!(sent["input"], request["input"]);
    assert_eq!(sent["tool_choice"], request["tool_choice"]);
    assert_eq!(sent["max_tool_calls"], 2);
    let mut nested_hosted = request.clone();
    nested_hosted["input"][1]["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"web_search"}));
    assert_eq!(
        client
            .post(&endpoint)
            .json(&nested_hosted)
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(seen.try_recv().is_err());
    for bad in [
        json!({"type":"allowed_tools","mode":"none","tools":[{"type":"function","name":"discovered"}]}),
        json!({"type":"function","name":"missing"}),
    ] {
        request["tool_choice"] = bad;
        assert_eq!(
            client
                .post(&endpoint)
                .json(&request)
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
    }
    request["tools"] = json!([{"type":"web_search"}]);
    request["tool_choice"] = json!("auto");
    assert_eq!(
        client
            .post(&endpoint)
            .json(&request)
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(seen.try_recv().is_err());
    shim_task.abort();
    backend.abort();
}

#[test]
fn echo_uses_backend_value_for_out_of_range_controls() {
    use tokmo_gateway::protocol::responses::ResponseEcho;
    let mut result = json!({"temperature":1.0,"top_p":0.9});
    ResponseEcho::capture(&json!({"temperature":3,"top_p":-0.1})).project(&mut result);
    assert_eq!(result, json!({"temperature":1.0,"top_p":0.9}));
}
