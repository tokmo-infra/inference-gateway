#![cfg(feature = "wan-zstd")]

use axum::{
    Extension, Json, Router,
    extract::{ConnectInfo, State},
    http::{HeaderMap, header},
    response::IntoResponse,
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, mpsc},
    task::JoinHandle,
};
use tokmo_gateway::{
    config::Rules,
    media,
    transport::{self, App, Inflight, budget::Budget, ingress::Registry, listener::Peer},
};

unsafe extern "C" {
    fn ZSTD_compressBound(n: usize) -> usize;
    fn ZSTD_compress(dst: *mut u8, cap: usize, src: *const u8, n: usize, level: i32) -> usize;
}

fn compress(src: &[u8]) -> Vec<u8> {
    // SAFETY: the test owns both distinct buffers and uses their slice bounds.
    let mut dst = vec![0; unsafe { ZSTD_compressBound(src.len()) }];
    let size = unsafe { ZSTD_compress(dst.as_mut_ptr(), dst.len(), src.as_ptr(), src.len(), 1) };
    assert!(size <= dst.len());
    dst.truncate(size);
    dst
}

async fn serve(router: Router) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (
        url,
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
    )
}

async fn backend(
    State(tx): State<mpsc::UnboundedSender<Value>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    assert!(!headers.contains_key("content-encoding"));
    assert!(!headers.contains_key("x-tokmo-body-sha256"));
    tx.send(json!({
        "model":body["model"],"messages":body["messages"],"stream":body["stream"],
        "session_present":headers.contains_key("x-session-id"),
    }))
    .unwrap();
    let usage = json!({"prompt_tokens":9,"completion_tokens":1,"total_tokens":10,
                       "prompt_tokens_details":{"cached_tokens":0}});
    if body["stream"] == true {
        let event = json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}],
                           "usage":usage});
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {event}\n\ndata: [DONE]\n\n"),
        )
            .into_response();
    }
    Json(
        json!({"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},
                "finish_reason":"stop"}],"usage":usage}),
    )
    .into_response()
}

#[tokio::test]
async fn wireguard_ingress_decodes_before_model_policy_and_rejects_invalid_frames() {
    let (tx, mut seen) = mpsc::unbounded_channel();
    let (origin, worker) = serve(Router::new()
        .fallback(post(backend))
        .layer(axum::extract::DefaultBodyLimit::max(16 << 20))
        .with_state(tx)).await;
    let models = [
        "deepseek-v4.1-flash-1214",
        "deepseek-v4.1-flash-1017",
        "kimi-k3.1-pro",
    ];
    let routes: serde_json::Map<_, _> = models
        .iter()
        .map(|m| (m.to_string(), json!(origin)))
        .collect();
    let mut bindings = serde_json::Map::new();
    for model in models {
        let (target, profile) = if model.starts_with("kimi") {
            ("router-contract", "official-first-v1")
        } else {
            ("dynamo-contract", "performance-default-v1")
        };
        bindings.insert(
            model.to_string(),
            json!({
                "target":target, "profile":profile, "namespace":"test", "version":"1",
                "endpoints":["chat/completions"],
                "session_affinity_header":(target == "dynamo-contract").then_some("X-Session-ID"),
                "router_media_disabled":target == "router-contract",
                "measured_usage":target == "dynamo-contract"
            }),
        );
    }
    let rules: Rules = serde_json::from_value(json!({
        "model_routes":routes, "backend_bindings":bindings
    }))
    .unwrap();
    rules.validate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("callers.json");
    let policy = |ip: &str| {
        json!({"plain_source_compat":true,"src_cidrs":[ip],"max_body_bytes":(13 << 20),
        "listeners":["plain"],"paths":["/v1/chat/completions"],"models":models})
    };
    std::fs::write(
        &file,
        json!({"callers":{"test":policy("10.98.0.2/32"),
        "other":policy("192.0.2.5/32"),
        "hk":{"hk_https_backhaul":true,"listeners":["tls"],"src_cidrs":["192.0.2.6/32"],
        "paths":["/v1/chat/completions"], "max_body_bytes":(256 << 20),
        "key_sha256":[hex::encode(Sha256::digest(b"hk-test"))]},
        "tls":{"listeners":["tls"],"src_cidrs":["192.0.2.6/32"],
        "key_sha256":[hex::encode(Sha256::digest(b"other-test"))]}}})
        .to_string(),
    )
    .unwrap();
    let registry = Registry::load(&file, None, false).unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let budget = Budget::new(160 << 20);
    let app = Arc::new(App {
        moonshot_messages_path: false,
        reasoning_keys: None,
        prompt_edge_identity: None,
        tls_callers: Some(transport::tls_callers::Metrics::new("0.125").unwrap()),
        ledger: None,
        node: "test".into(),
        callers: Some(arc_swap::ArcSwap::from_pointee(registry)),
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
        body_budget: budget.clone(),
        stream_budget: Budget::new(1 << 20),
        inflight: Inflight::new(4),
        cpu: Arc::new(Semaphore::new(2)),
        metrics: Default::default(),
        workers: 2,
        rules_path: Default::default(),
        bandwidth: None,
    });
    // Only the test harness sets ConnectInfo. An HTTP header cannot provide this.
    let ingress = |peer: &str| {
        transport::router(app.clone()).layer(Extension(ConnectInfo(Peer(peer.parse().unwrap()))))
    };
    let (url, shim) = serve(ingress("10.98.0.2:1234")).await;
    let (other, second) = serve(ingress("192.0.2.5:1234")).await;
    let text: String = (0..2500)
        .map(|i| format!("case {i}: test case\n"))
        .collect();
    let send = |base: &str, plain: &[u8], payload: Vec<u8>| {
        client
            .post(format!("{base}/v1/chat/completions"))
            .header("content-type", "application/json; charset=utf-8")
            .header("content-encoding", "zstd")
            .header("x-tokmo-body-sha256", hex::encode(Sha256::digest(plain)))
            .header("x-session-id", "wan-smoke")
            .body(payload)
    };
    // Model the authenticated TLS dispatch boundary with a synthetic peer.
    let tls = transport::public_router(app.clone(), transport::ingress::Listener::Tls)
        .layer(Extension(ConnectInfo(Peer("192.0.2.6:1234".parse().unwrap()))));
    let (hk, hk_task) = serve(tls).await;
    let sample = |text: &str| serde_json::to_vec(&json!({"model":models[2],
        "messages":[{"role":"user","content":text}]})).unwrap();
    let body = sample(&text);
    for key in ["other-test", "invalid"] {
        let r = send(&hk, &body, compress(&body)).bearer_auth(key).send().await.unwrap();
        assert!(r.status().is_client_error());
        assert!(seen.try_recv().is_err());
    }
    let big = sample(&(0..9000).map(|i| format!("case {i}: test case\n")).collect::<String>());
    assert!(big.len() <= 64 * compress(&big).len());
    assert!(big.len() > 131072 && compress(&big).len() < 131072);
    let r = send(&hk, &big, compress(&big)).bearer_auth("hk-test").send().await.unwrap();
    assert_eq!(r.status(), 429);
    assert!(seen.try_recv().is_err());
    let r = send(&hk, &body, compress(&body)).bearer_auth("hk-test").send().await.unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    assert_eq!(seen.try_recv().unwrap()["messages"][0]["content"], text);
    // Deterministic high-entropy Base64 yields a wire frame and a JSON body
    // both larger than 8 MiB. The same request still pays the TLS byte budget.
    let mut state = 1214u32;
    let binary: Vec<u8> = (0..(9 << 20))
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let content = STANDARD.encode(binary);
    let mut raw = sample(&content);
    let wire = compress(&raw);
    assert!(wire.len() > 8 << 20 && wire.len() < raw.len());
    let r = send(&hk, &raw, wire.clone()).bearer_auth("hk-test").send().await.unwrap();
    assert_eq!(r.status(), 413);
    assert!(seen.try_recv().is_err());
    let r = send(&url, &raw, wire).send().await.unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    assert!(seen.try_recv().unwrap()["messages"][0]["content"] == content);
    // Exceed the caller limit after expansion only, then on the wire too.
    raw.resize((13 << 20) + 1, b' ');
    let wire = compress(&raw);
    assert!(wire.len() < 13 << 20);
    for payload in [wire, raw.clone()] {
        assert_eq!(send(&url, &raw, payload).send().await.unwrap().status(), 413);
    }
    assert!(seen.try_recv().is_err());
    hk_task.abort();
    for model in models {
        if let Ok(dir) = std::env::var("WAN_FIXTURE_DIR") {
            // Optional cross-language fixture written by the New API sender test.
            let load = |ext: &str| {
                std::fs::read(std::path::Path::new(&dir).join(format!("{model}.{ext}"))).unwrap()
            };
            let original: Value = serde_json::from_slice(&load("json")).unwrap();
            let response = client
                .post(format!("{url}/v1/chat/completions"))
                .header("content-type", "application/json")
                .header("content-encoding", "zstd")
                .header("x-tokmo-body-sha256", load("sha256"))
                .header("x-session-id", "wan-smoke")
                .body(load("zst"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert!(response.text().await.unwrap().contains("[DONE]"));
            let sent = seen.try_recv().unwrap();
            assert_eq!(sent["messages"], original["messages"]);
            assert_eq!(sent["model"], model);
        }
        for stream in [false, true] {
            let msg = json!({"model":model,"stream":stream,
                "messages":[{"role":"user","content":text}]});
            let plain = serde_json::to_vec(&msg).unwrap();
            let uncompressed = client
                .post(format!("{url}/v1/chat/completions"))
                .header("x-session-id", "wan-smoke")
                .json(&msg)
                .send()
                .await
                .unwrap();
            assert_eq!(
                uncompressed.status(),
                200,
                "{}",
                uncompressed.text().await.unwrap()
            );
            let first = uncompressed.text().await.unwrap();
            let before = seen.try_recv().unwrap();
            let result = send(&url, &plain, compress(&plain)).send().await.unwrap();
            assert_eq!(result.status(), 200, "{}", result.text().await.unwrap());
            let reply = result.text().await.unwrap();
            let second = seen.try_recv().unwrap();
            assert_eq!(second["session_present"], before["session_present"]);
            assert_eq!(second["messages"], before["messages"]);
            assert_eq!(second["model"], before["model"]);
            assert_eq!(second["stream"], before["stream"]);
            assert_eq!(reply.contains("[DONE]"), stream);
            assert_eq!(first.contains("[DONE]"), stream);
            assert!(reply.contains("ok"));
            assert_eq!(
                reply.contains("prompt_tokens"),
                first.contains("prompt_tokens")
            );
        }
    }
    let msg =
        serde_json::to_vec(&json!({"model":models[0],"messages":[{"role":"user","content":text}]}))
            .unwrap();
    let frame = compress(&msg);
    let bad = [
        send(&url, &msg, frame[..frame.len() - 1].to_vec()),
        send(&url, &msg, [frame.clone(), frame.clone()].concat()),
        send(&url, b"mismatch", frame.clone()),
        send(&url, &msg, frame.clone()).header("content-encoding", "gzip"),
        send(&url, &msg, frame.clone()).header("x-tokmo-body-sha256", "ff"),
        send(&url, &msg, b"invalid".to_vec()),
        send(&other, &msg, frame.clone()).header("x-forwarded-for", "10.98.0.2"),
    ];
    for request in bad {
        assert_eq!(request.send().await.unwrap().status(), 400);
    }
    let repeated = vec![b'a'; 100_000];
    assert_eq!(
        send(&url, &repeated, compress(&repeated))
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    // Simulate other requests occupying all but 4 MiB of the shared budget.
    let mut busy = budget.reservation();
    busy.resize(156 << 20).unwrap();
    let large: Vec<_> = (0..44_000u32)
        .flat_map(|i| {
            i.to_string()
                .into_bytes()
                .into_iter()
                .chain(b" - payload ".iter().copied())
        })
        .collect();
    assert_eq!(
        send(&url, &large, compress(&large))
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
    drop(busy);
    let oversized = vec![0u8; (8 << 20) + 1];
    assert_eq!(
        send(&url, &oversized, compress(&oversized))
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    let denied = br#"{"model":"unknown","messages":[{"role":"user","content":"test"}]}"#;
    assert_eq!(
        send(&url, denied, compress(denied))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert!(seen.try_recv().is_err());
    assert_eq!(budget.used(), 0);
    worker.abort();
    shim.abort();
    second.abort();
}
