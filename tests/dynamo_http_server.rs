// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0
//! Test-only real Dynamo HTTP service with deterministic engine facts. No GPU.
//! The Python fixture copies this target into the pinned checkout and removes it.

use anyhow::Result;
use dynamo_llm::http::service::service_v2::HttpService;
use dynamo_llm::model_card::ModelDeploymentCard;
use dynamo_llm::protocols::Annotated;
use dynamo_llm::protocols::common::extensions::{
    AGENT_CONTEXT_CONTEXT_KEY, AgentContext, SESSION_AFFINITY_CONTEXT_KEY, SessionAffinityId,
};
use dynamo_llm::protocols::openai::chat_completions::{
    NvCreateChatCompletionRequest, NvCreateChatCompletionStreamResponse,
};
use dynamo_llm::protocols::openai::common_ext::CommonExtProvider;
use dynamo_llm::protocols::common::StopConditionsProvider;
use dynamo_runtime::CancellationToken;
use dynamo_runtime::pipeline::{
    AsyncEngine, AsyncEngineContextProvider, ManyOut, ResponseStream, SingleIn, async_trait,
};
use serde_json::{Value, json};
use std::{io::Write, path::PathBuf, sync::Arc, time::Duration};

const MODEL: &str = "deepseek-v4.1-flash-1017";
struct Engine(PathBuf);

fn append(path: PathBuf, value: Value) {
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    writeln!(file, "{value}").unwrap();
}

#[async_trait]
impl AsyncEngine<SingleIn<NvCreateChatCompletionRequest>,
    ManyOut<Annotated<NvCreateChatCompletionStreamResponse>>, anyhow::Error> for Engine {
    async fn generate(&self, request: SingleIn<NvCreateChatCompletionRequest>)
        -> Result<ManyOut<Annotated<NvCreateChatCompletionStreamResponse>>> {
        let (request, context) = request.transfer(());
        let ctx = context.context();
        let case: Value = serde_json::from_slice(&std::fs::read(self.0.join("case.json"))?)?;
        // HttpService has parsed/converted the HTTP request before this AsyncEngine boundary.
        let affinity = context.get_optional::<SessionAffinityId>(SESSION_AFFINITY_CONTEXT_KEY)
            .map_err(anyhow::Error::msg)?;
        let agent = context.get_optional::<AgentContext>(AGENT_CONTEXT_CONTEXT_KEY)
            .map_err(anyhow::Error::msg)?;
        let nvext = request.nvext.as_ref();
        append(self.0.join("requests.jsonl"), serde_json::to_value(&request)?);
        append(self.0.join("effective.jsonl"), json!({
            "route_context": {
                "affinity": affinity.as_ref().map(|id| id.as_str()),
                "agent_session": agent.as_ref().map(|a| a.session_id.as_str()),
                "agent_parent": agent.as_ref().and_then(|a| a.parent_session_id.as_deref()),
                "cache_salt": nvext.and_then(|n| n.cache_salt.as_deref()),
                "prefill_worker": nvext.and_then(|n| n.prefill_worker_id),
                "decode_worker": nvext.and_then(|n| n.decode_worker_id),
            },
            "guided_json": request.get_guided_json(),
            "stop": request.extract_stop_conditions()?,
        }));
        let scenario = case["scenario"].as_str().unwrap_or("text").to_owned();
        if scenario == "stall" {
            let ctx = ctx.clone();
            let root = self.0.clone();
            tokio::spawn(async move {
                ctx.killed().await;
                append(root.join("cancelled.jsonl"), json!({"cancelled": true}));
            });
        }
        let cached = case.get("cached").cloned().unwrap_or(json!(3));
        let usage = json!({"prompt_tokens":10,"completion_tokens":2,"total_tokens":12,
            "prompt_tokens_details":{"cached_tokens":cached}});
        let matched_stop = request.nvext.as_ref().and_then(|ext| ext.extra_fields.as_ref())
            .filter(|fields| fields.iter().any(|field| field == "stop_reason"))
            .and_then(|_| case.get("stop_reason"))
            .filter(|reason| !reason.is_null()).cloned();
        let frame = move |delta: Value, finish: Value, usage: Value, empty: bool| {
            let metadata = if finish.is_null() { None } else {
                matched_stop.as_ref().map(|reason| json!({"stop_reason": reason}))
            };
            Annotated::from_data(serde_json::from_value(json!({
                "id":"chatcmpl-fixture","object":"chat.completion.chunk","created":1,
                "model":MODEL,"choices":if empty {json!([])} else {json!([
                    {"index":0,"delta":delta,"finish_reason":finish}])},"usage":usage,"nvext":metadata
            })).unwrap())
        };
        let stream = async_stream::stream! {
            if case["reasoning"] == true {
                yield frame(json!({"role":"assistant","reasoning_content":"synthetic reasoning"}), Value::Null, usage.clone(), false);
            }
            if scenario == "tools" {
                yield frame(json!({"role":"assistant","tool_calls":[{"index":0,"id":"call_lookup","type":"function",
                    "function":{"name":"lookup","arguments":"{\"value\":"}}]}), Value::Null, usage.clone(), false);
                yield frame(json!({"tool_calls":[{"index":0,"function":{"arguments":"42}"}}]}), Value::Null, Value::Null, false);
            } else {
                yield frame(json!({"role":"assistant","content":case["answer"].as_str().unwrap_or("OK")}), Value::Null,
                    if case["late_usage"] == true {Value::Null} else {usage.clone()}, false);
            }
            if scenario == "stall" {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            if scenario != "eof" {
                let finish = if scenario == "tools" {"tool_calls"} else if scenario == "length" {"length"} else {"stop"};
                yield frame(json!({}), json!(finish), Value::Null, false);
            }
            yield frame(json!({}), Value::Null, usage, true);
        };
        Ok(ResponseStream::new(Box::pin(stream), ctx))
    }
}

#[tokio::test]
#[ignore = "started and stopped by the opt-in Shim HTTP integration fixture"]
async fn serve_shim_fixture() {
    let root = PathBuf::from(std::env::var("SHIM_LOOPBACK_DIR").unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let service = HttpService::builder().host("127.0.0.1").port(port)
        .enable_chat_endpoints(true).enable_cmpl_endpoints(false)
        .enable_responses_endpoints(true).enable_anthropic_endpoints(true).build().unwrap();
    let card = ModelDeploymentCard::with_name_only(MODEL);
    service.model_manager().add_chat_completions_model(MODEL, card.mdcsum(), Arc::new(Engine(root.clone()))).unwrap();
    let cancel = CancellationToken::new();
    let join = service.spawn_with_listener(cancel.clone(), listener).await;
    std::fs::write(root.join("ready.json"), json!({"url":format!("http://127.0.0.1:{port}")}).to_string()).unwrap();
    tokio::time::timeout(Duration::from_secs(3600), async {
        while !root.join("stop").exists() { tokio::time::sleep(Duration::from_millis(50)).await; }
    }).await.unwrap();
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), join).await.unwrap().unwrap().unwrap();
}
