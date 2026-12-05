use axum::{Router, body::Bytes, extract::State, response::IntoResponse, routing::post};
use serde_json::{Value, json};
use std::sync::Arc;
use tokmo_gateway::history::{self, Cluster, LocalHistory, Turn};

#[test]
fn history_scope_branching_restart_and_expiry() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history");
    let key = "1".repeat(64);
    let id = format!("resp_shim_a_{}_{}", "a".repeat(32), "b".repeat(32));
    let child = format!("resp_shim_a_{}_{}", "a".repeat(32), "c".repeat(32));
    let mut local = LocalHistory::open(&path, 128 * 1024 * 1024, 86400.).unwrap();
    local
        .dispatch(
            "write",
            &[
                json!(id),
                json!(key),
                json!("model"),
                Value::Null,
                json!([{"role":"user","content":"中文🙂"}]),
                json!([{"type":"function_call","call_id":"call","arguments":"{}"}]),
            ],
        )
        .unwrap();
    let first = local
        .dispatch("read", &[json!(id), json!(key), json!("model")])
        .unwrap();
    assert_eq!(first.as_array().unwrap().len(), 2);
    assert_eq!(
        local
            .dispatch("read", &[json!(id), json!("2".repeat(64)), json!("model")])
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(
        local
            .dispatch("read", &[json!(id), json!(key), json!("other")])
            .unwrap_err()
            .status,
        404
    );
    local
        .dispatch(
            "write",
            &[
                json!(child),
                json!(key),
                json!("model"),
                json!(id),
                json!([{"type":"function_call_output","call_id":"call","output":"42"}]),
                json!([]),
            ],
        )
        .unwrap();
    assert_eq!(
        local
            .dispatch("read", &[json!(id), json!(key), json!("model")])
            .unwrap(),
        first
    );
    drop(local);
    let mut local = LocalHistory::open(&path, 128 * 1024 * 1024, 86400.).unwrap();
    assert_eq!(
        local
            .dispatch("read", &[json!(child), json!(key), json!("model")])
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let db = rusqlite::Connection::open(path.join("responses.sqlite3")).unwrap();
    db.execute("UPDATE sessions SET expires=0", []).unwrap();
    assert_eq!(
        local
            .dispatch("read", &[json!(id), json!(key), json!("model")])
            .unwrap_err()
            .status,
        404
    );
    local.dispatch("cleanup", &[]).unwrap();
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM turns", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        history::encode(&json!(["中文🙂"])),
        br#"["\u4e2d\u6587\ud83d\ude42"]"#
    );
}

async fn peer(
    State(cluster): State<Arc<Cluster>>,
    headers: http::HeaderMap,
    bytes: Bytes,
) -> axum::response::Response {
    match cluster.peer_request(&headers, &bytes).await {
        Ok(value) => axum::Json(value).into_response(),
        Err(e) => http::StatusCode::from_u16(e.status)
            .unwrap()
            .into_response(),
    }
}
async fn cross_node_check(prefer_local: bool, status: &str) {
    let root = tempfile::tempdir().unwrap();
    let a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let ca = Cluster::new(
        root.path().join("a"),
        "a".into(),
        vec![b'c'; 32],
        None,
        Some("b".into()),
        Some(format!("http://{}", b.local_addr().unwrap())),
        client.clone(),
        128 * 1024 * 1024,
        prefer_local,
    )
    .await
    .unwrap();
    let cb = Cluster::new(
        root.path().join("b"),
        "b".into(),
        vec![b'c'; 32],
        None,
        Some("a".into()),
        Some(format!("http://{}", a.local_addr().unwrap())),
        client,
        128 * 1024 * 1024,
        prefer_local,
    )
    .await
    .unwrap();
    let task_a = tokio::spawn(
        axum::serve(
            a,
            Router::new()
                .route(history::PEER_PATH, post(peer))
                .with_state(ca.clone()),
        )
        .into_future(),
    );
    let task_b = tokio::spawn(
        axum::serve(
            b,
            Router::new()
                .route(history::PEER_PATH, post(peer))
                .with_state(cb.clone()),
        )
        .into_future(),
    );
    let scope = ca.contract_scope("v1.test");
    if prefer_local {
        for _ in 0..32 {
            assert!(
                ca.allocate(None, &scope, "model")
                    .await
                    .unwrap()
                    .starts_with("resp_shim_a_")
            );
            assert!(
                cb.allocate(None, &scope, "model")
                    .await
                    .unwrap()
                    .starts_with("resp_shim_b_")
            );
        }
    }
    let mut body = json!({"input":"remember CEDAR","store":true});
    let turn = Turn::prepare(
        ca.clone(),
        &mut body,
        "model",
        &http::HeaderMap::new(),
        Some(&scope),
    )
    .await
    .unwrap()
    .unwrap();
    let parent = turn.id.clone();
    assert_eq!(body["store"], false);
    let mut capture = history::events::Events::new(turn);
    let first=capture.feed(b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"backend\",\"status\":\"in_progress\"}}\n\n").unwrap();
    assert!(String::from_utf8(first).unwrap().contains(&parent));
    let completion = format!(
        "event: response.{status}\ndata: {}\n\n",
        json!({
        "type":format!("response.{status}"),"response":{"id":"backend","status":status,
        "output":[{"role":"assistant","content":"OK"}],"incomplete_details":{"reason":"max_output_tokens"}}})
    );
    for part in completion.as_bytes().chunks(3) {
        assert!(capture.feed(part).unwrap().is_empty());
    }
    assert_eq!(
        cb.call("read", vec![json!(parent), json!(scope), json!("model")])
            .await
            .unwrap_err()
            .status,
        404
    );
    assert!(
        String::from_utf8(capture.finish().await.unwrap())
            .unwrap()
            .contains(&format!("response.{status}"))
    );
    let mut child_body = json!({"input":"repeat","previous_response_id":parent,"store":false});
    let child = Turn::prepare(
        cb.clone(),
        &mut child_body,
        "model",
        &http::HeaderMap::new(),
        Some(&scope),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(child_body.to_string().contains("CEDAR"));
    assert!(child_body.get("previous_response_id").is_none());
    child
        .persist(&json!({"status":"completed","output":[]}))
        .await
        .unwrap();
    assert_eq!(
        ca.call("read", vec![json!(child.id), json!(scope), json!("model")])
            .await
            .unwrap_err()
            .status,
        404
    );
    let mut wrong = json!({"input":"repeat","previous_response_id":parent});
    assert_eq!(
        Turn::prepare(
            cb.clone(),
            &mut wrong,
            "model",
            &http::HeaderMap::new(),
            Some(&"2".repeat(64))
        )
        .await
        .err()
        .unwrap()
        .status,
        404
    );
    task_a.abort();
    task_b.abort();
}

#[tokio::test]
async fn cross_node_commit_gate_and_stateless_continuation() {
    cross_node_check(false, "completed").await;
    cross_node_check(false, "incomplete").await;
}
#[tokio::test]
async fn local_placement_keeps_peer_access_and_existing_owner() {
    cross_node_check(true, "completed").await;
    cross_node_check(true, "incomplete").await;
}

#[tokio::test]
async fn incomplete_json_is_continuable_but_failed_or_unfinished_is_not() {
    let root = tempfile::tempdir().unwrap();
    let cluster = Cluster::new(
        root.path().join("local"),
        "a".into(),
        vec![b'c'; 32],
        None,
        None,
        None,
        reqwest::Client::new(),
        128 * 1024 * 1024,
        true,
    )
    .await
    .unwrap();
    let scope = cluster.contract_scope("v1.test");
    for status in ["incomplete", "failed", "cancelled", "in_progress"] {
        let mut body = json!({"input":"remember marker","store":true});
        let turn = Turn::prepare(
            cluster.clone(),
            &mut body,
            "model",
            &http::HeaderMap::new(),
            Some(&scope),
        )
        .await
        .unwrap()
        .unwrap();
        turn.persist(
            &json!({"status":status,"output":[{"role":"assistant","content":"partial answer"}]}),
        )
        .await
        .unwrap();
        let mut next = json!({"input":"continue","previous_response_id":turn.id,"store":false});
        let result = Turn::prepare(
            cluster.clone(),
            &mut next,
            "model",
            &http::HeaderMap::new(),
            Some(&scope),
        )
        .await;
        if status == "incomplete" {
            assert!(result.is_ok());
            assert!(next["input"].to_string().contains("partial answer"));
            assert!(next["input"].to_string().contains("remember marker"));
        } else {
            assert_eq!(result.err().unwrap().status, 404);
        }
    }
}
