use axum::{Json, Router, response::IntoResponse, routing::post};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{os::unix::fs::PermissionsExt, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Notify, Semaphore, mpsc, oneshot},
    task::JoinHandle,
};
use tokmo_gateway::{
    config::Rules,
    history::{Cluster, unix::{Authority, Config, Init}},
    media,
    transport::{
        self, App, Inflight,
        budget::Budget,
        ingress::{Listener, Registry},
        listener::{LimitedListener, Peer},
    },
};
async fn serve(r: Router) -> (String, JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    (
        format!("http://{addr}"),
        tokio::spawn(async move {
            axum::serve(
                LimitedListener::new(l, 32),
                r.into_make_service_with_connect_info::<Peer>(),
            )
            .await
            .unwrap();
        }),
    )
}
#[tokio::test]
async fn authorized_conversation_replays_committed_json_and_stream_turns() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let unblock = release.clone();
    let (backend,bt)=serve(Router::new().route("/v1/responses", post(move |headers:http::HeaderMap, Json(b):Json<Value>| {let tx=tx.clone();let unblock=unblock.clone();async move{
  assert!(!headers.contains_key("idempotency-key"));
  assert!(b["conversation"].is_null());assert_eq!(b["store"],false);
  tx.send((headers["x-tenant-id"].to_str().unwrap().to_owned(), b.clone())).unwrap();
  let input = b["input"].as_array().and_then(|items| items.last()).unwrap_or(&b["input"]).to_string();
  if input.contains("hold-unique") { unblock.notified().await; }
  if input.contains("broken-unique") { return http::StatusCode::NOT_FOUND.into_response(); }
  let reply=json!({"id":"resp_fake","object":"response","status":"completed","model":"fixture","output":[{"id":"msg_cpu","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"remembered-answer"}]}],"usage":{"input_tokens":5,"output_tokens":2,"total_tokens":7,"input_tokens_details":{"cached_tokens":0}}});
  if b["stream"]==true {let e=json!({"type":"response.completed","response":reply});return ([("content-type","text/event-stream")],format!("event: response.completed\ndata: {e}\n\ndata: [DONE]\n\n")).into_response()};Json(reply).into_response()
 }}))).await;
    let dir = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp").unwrap();
    let conf = dir.path().join("callers.json");
    let key = "fixture-channel-a";
    let other = "fixture-channel-b";
    let policy = |k: &str| json!({"listeners":["plain","tls"],"key_sha256":[hex::encode(Sha256::digest(k))],"src_cidrs":["127.0.0.1/32"],"paths":["/v1/conversations","/v1/conversations/{id}","/v1/responses"],"models":["fixture"]});
    std::fs::write(
        &conf,
        json!({"callers":{"a":policy(key),"b":policy(other)}}).to_string(),
    )
    .unwrap();
    let callers = Registry::load(&conf, None, false).unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .build()
        .unwrap();
    let socket = dir.path().join("history.sock");
    let config = |init| Config {socket:socket.clone(), directory:dir.path().join("history"),
        owner:"test".into(), key:vec![1;32], identity_key:None, capacity:256<<20, init};
    let authority = Authority::bind(config(Init::CreateNew)).await.unwrap();
    let (stop, stopped) = oneshot::channel();
    let authority_task = tokio::spawn(authority.serve_until(async { let _ = stopped.await; }));
    let history = Cluster::new_unix(
        socket.clone(),
        "test".into(),
        vec![1; 32],
        None,
        None,
        None,
        client.clone(),
        true,
        true,
    )
    .await
    .unwrap();
    let rules:Rules=serde_json::from_value(json!({"model_routes":{"fixture":backend},"backend_bindings":{"fixture":{"target":"dynamo-contract","namespace":"fixture","profile":"fixture","version":"1","endpoints":["responses"],"measured_usage":true,"responses_history":"shim"}}})).unwrap();
    rules.validate().unwrap();
    let app = Arc::new(App {
        moonshot_messages_path: false,
        selected_origin_check: None,
        tls_callers: None,
        ledger: None,
        node: "test".into(),
        callers: Some(arc_swap::ArcSwap::from_pointee(callers)),
        failure_log: None,
        failure_log_unavailable: false,
        rules: arc_swap::ArcSwap::from_pointee(rules),
        client: client.clone(),
        media: media::Adapter::new(false, false, "", false).unwrap(),
        history: Some(history),
        history_models: ["*".into()].into(),
        tenant: "test".into(),
        reasoning_keys: None,
        prompt_edge_identity: None,
        key: vec![3; 32],
        legacy_cache: None,
        body_budget: Budget::new(256 << 20),
        stream_budget: Budget::new(256 << 20),
        inflight: Inflight::new(16),
        cpu: Arc::new(Semaphore::new(2)),
        metrics: Default::default(),
        workers: 2,
        rules_path: Default::default(),
        bandwidth: None,
    });
    let (url, gt) = serve(transport::public_router(app.clone(), Listener::Tls)).await;
    let (second, gt2) = serve(transport::public_router(app.clone(), Listener::Tls)).await;
    let base = format!("{url}/v1/conversations");
    let post = |k: &str, b: &Value| {
        client
            .post(format!("{second}/v1/responses"))
            .bearer_auth(k)
            .header("Idempotency-Key", hex::encode(Sha256::digest(b.to_string())))
            .json(b)
            .send()
    };
    let start = client
        .post(&base)
        .bearer_auth(key)
        .header("Idempotency-Key", "a".repeat(64))
        .json(&json!({"metadata":{"project":"cpu"}}))
        .send()
        .await
        .unwrap();
    let status = start.status();
    let c: Value = start.json().await.unwrap();
    assert!(status.is_success(), "{status} {c}");
    assert_eq!(c["object"], "conversation");
    let id = c["id"].as_str().unwrap();
    let get = format!("{base}/{id}");
    assert_eq!(
        client
            .get(&get)
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap(),
        c
    );
    assert_eq!(
        client
            .get(&get)
            .bearer_auth(other)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(client.post(&base).bearer_auth(key).header("Idempotency-Key", "a".repeat(64))
        .json(&json!({"metadata":{"project":"cpu"}})).send().await.unwrap().json::<Value>().await.unwrap(), c);
    assert_eq!(client.post(&base).bearer_auth(key).header("Idempotency-Key", "a".repeat(64))
        .json(&json!({"metadata":{"project":"different"}})).send().await.unwrap().status(), 409);
    let req = json!({"model":"fixture","conversation":id,"input":"first-turn"});
    assert_eq!(client.post(format!("{url}/v1/responses")).bearer_auth(key).json(&req).send().await.unwrap().status(), 400);
    assert_eq!(post(other, &req).await.unwrap().status(), 404);
    let mut bad = req.clone();
    bad["previous_response_id"] = json!("resp_something");
    assert_eq!(post(key, &bad).await.unwrap().status(), 400);
    assert!(rx.try_recv().is_err());
    // Both accounts can infer. Changing the prefix policy on this generic Dynamo
    // binding must neither transfer ownership nor invalidate an existing conversation.
    let mut shared_prefix = None;
    for isolated in [false, true, false] {
        let mut rules = (**app.rules.load()).clone();
        rules.backend_bindings.get_mut("fixture").unwrap().isolate_prefix_cache_per_caller = isolated;
        app.rules.store(Arc::new(rules));
        let mut prefixes = Vec::new();
        for actor in [key, other] {
            let inline = json!({"model":"fixture","input":"same public prefix","store":false});
            assert_eq!(post(actor, &inline).await.unwrap().status(), 200);
            prefixes.push(rx.try_recv().unwrap().0);
        }
        assert_eq!(prefixes[0] != prefixes[1], isolated);
        let shared = shared_prefix.get_or_insert_with(|| prefixes[0].clone());
        assert_eq!(prefixes[0] != *shared, isolated);
        assert_eq!(client.get(&get).bearer_auth(key).send().await.unwrap().status(), 200);
        assert_eq!(client.get(&get).bearer_auth(other).send().await.unwrap().status(), 404);
        assert_eq!(post(other, &req).await.unwrap().status(), 404);
        assert!(rx.try_recv().is_err());
    }
    let retryable = || {
        client
            .post(format!("{url}/v1/responses"))
            .bearer_auth(key)
            .header("Idempotency-Key", "b".repeat(64))
            .json(&req)
            .send()
    };
    let first = retryable().await.unwrap();
    let status = first.status();
    let v: Value = first.json().await.unwrap();
    assert!(status.is_success(), "{status} {v}");
    assert_eq!(v["conversation"]["id"], id);
    assert_eq!(v["store"], true);
    let (prefix, seen) = rx.try_recv().unwrap();
    assert_eq!(Some(prefix), shared_prefix);
    assert!(seen["input"].to_string().contains("first-turn"));
    let dup = retryable().await.unwrap();
    assert_eq!(dup.status(), 409);
    assert_eq!(
        dup.json::<Value>().await.unwrap()["error"]["code"],
        "idempotency_conflict"
    );
    assert!(rx.try_recv().is_err());
    let s = post(
        key,
        &json!({"model":"fixture","conversation":{"id":id},"input":"second-turn","stream":true}),
    )
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .text()
    .await
    .unwrap();
    assert!(s.contains("response.completed") && s.contains(id), "{s}");
    let seen = rx.try_recv().unwrap().1["input"].to_string();
    for marker in ["first-turn", "remembered-answer", "second-turn"] {
        assert!(seen.contains(marker), "{seen}");
    }
    post(
        key,
        &json!({"model":"fixture","conversation":id,"input":"third-turn"}),
    )
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    assert!(
        rx.try_recv().unwrap().1["input"]
            .to_string()
            .contains("second-turn")
    );
    let holding = json!({"model":"fixture","conversation":id,"input":"hold-unique"});
    let held = tokio::spawn(post(key, &holding));
    let input = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await.unwrap().unwrap();
    assert!(input.1["input"].to_string().contains("hold-unique"));
    let busy = post(key, &json!({"model":"fixture","conversation":id,"input":"busy-unique","stream":true})).await.unwrap();
    assert_eq!(busy.status(), 409);
    assert_eq!(busy.json::<Value>().await.unwrap()["error"]["code"], "conversation_busy");
    assert!(rx.try_recv().is_err());
    release.notify_one();
    assert_eq!(held.await.unwrap().unwrap().status(), 200);
    let failure = json!({"model":"fixture","conversation":id,"input":"broken-unique"});
    assert_eq!(post(key, &failure).await.unwrap().status(), 503);
    assert!(rx.try_recv().is_ok());
    stop.send(()).unwrap();
    authority_task.await.unwrap().unwrap();
    assert_eq!(client.get(&get).bearer_auth(key).send().await.unwrap().status(), 503);
    let authority = Authority::bind(config(Init::Existing)).await.unwrap();
    let (stop, stopped) = oneshot::channel();
    let authority_task = tokio::spawn(authority.serve_until(async { let _ = stopped.await; }));
    let duplicate = post(key, &failure).await.unwrap();
    assert_eq!(duplicate.status(), 409);
    let duplicate = duplicate.json::<Value>().await.unwrap();
    assert_eq!(duplicate["error"]["code"], "idempotency_conflict");
    assert!(duplicate["error"]["message"].as_str().unwrap().contains("no commit"));
    assert!(rx.try_recv().is_err());
    assert_eq!(post(key, &json!({"model":"fixture","conversation":id,"input":"after-restart"})).await.unwrap().status(), 200);
    let replay = rx.try_recv().unwrap().1["input"].to_string();
    assert!(replay.contains("hold-unique") && !replay.contains("broken-unique") && !replay.contains("busy-unique"));
    gt.abort();
    gt2.abort();
    stop.send(()).unwrap();
    authority_task.await.unwrap().unwrap();
    bt.abort();
}
