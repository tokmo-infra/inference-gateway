use super::*;
use crate::history::events::Events;

const OWNER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BINDING: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const SECOND: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const MODEL: &str = "model";

async fn open(directory: &Path, strict_local: bool) -> Arc<Cluster> {
    Cluster::new(
        directory.to_path_buf(),
        "a".into(),
        vec![1; 32],
        None,
        None,
        None,
        reqwest::Client::new(),
        128 << 20,
        true,
    )
    .await
    .unwrap()
    .with_strict_local(strict_local)
}

async fn create(cluster: &Cluster, items: Vec<Value>) -> Value {
    cluster
        .create_conversation(OWNER, json!({"name":"fixture"}), items)
        .await
        .unwrap()
}

async fn turn(cluster: &Arc<Cluster>, body: &mut Value) -> Result<Option<Turn>> {
    Turn::prepare_conversation(cluster.clone(), body, MODEL, OWNER, BINDING).await
}

async fn prepare(cluster: &Arc<Cluster>, body: &mut Value) -> Turn {
    turn(cluster, body).await.unwrap().unwrap()
}

fn terminal(text: &str) -> String {
    let event = json!({"type":"response.incomplete", "response":{"status":"incomplete",
        "output":[{"role":"assistant","content":text}]}});
    format!("event: response.incomplete\ndata: {event}\n\ndata: [DONE]\n\n")
}

#[tokio::test]
async fn replay_across_restart_and_bindings_with_store_false() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history");
    let cluster = open(&path, true).await;
    let seed = json!({"role":"user","content":"中文🙂"});
    let created = create(&cluster, vec![seed.clone()]).await;
    let id = created["id"].as_str().unwrap();
    assert_eq!(created["object"], "conversation");
    assert_eq!(cluster.get_conversation(id, OWNER).await.unwrap(), created);
    assert!(created.get("items").is_none());
    assert_eq!(
        cluster
            .get_conversation(id, OTHER)
            .await
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(
        Turn::prepare_conversation(
            cluster.clone(),
            &mut json!({"conversation":id}),
            MODEL,
            OTHER,
            SECOND
        )
        .await
        .err()
        .unwrap()
        .status,
        404
    );

    let mut body = json!({"conversation":{"id":id},"input":"hello","store":false});
    let first = prepare(&cluster, &mut body).await;
    assert_eq!(
        body,
        json!({"store":false,"input":[seed,{"role":"user","content":"hello"}]})
    );
    let output =
        json!({"type":"function_call","name":"lookup","call_id":"call_1","arguments":"{}"});
    let mut response = json!({"status":"completed","output":[output]});
    first.project(&mut response).unwrap();
    assert_eq!(response["conversation"], json!({"id":id}));
    assert!(response["previous_response_id"].is_null());
    assert_eq!(response["store"], false);
    first.persist(&response).await.unwrap();
    assert!(parse_id(&first.id).is_none());
    let mut legacy = json!({"previous_response_id":first.id,"input":"try previous"});
    assert_eq!(
        Turn::prepare(
            cluster.clone(),
            &mut legacy,
            MODEL,
            &http::HeaderMap::new(),
            Some(BINDING)
        )
        .await
        .err()
        .unwrap()
        .status,
        404
    );
    drop(first);
    drop(cluster);

    let cluster = open(&path, true).await;
    for (model, binding) in [(MODEL, SECOND), ("different-model", BINDING)] {
        let mut body = json!({"conversation":id});
        assert_eq!(
            Turn::prepare_conversation(cluster.clone(), &mut body, model, OWNER, binding)
                .await
                .err()
                .unwrap()
                .status,
            404
        );
        assert_eq!(body, json!({"conversation":id}));
    }
    let result = json!({"type":"function_call_output","call_id":"call_1","output":"42"});
    let mut next = json!({"conversation":id,"input":[result]});
    prepare(&cluster, &mut next).await;
    assert_eq!(
        next["input"],
        json!([seed,{"role":"user","content":"hello"},output,result])
    );
}

#[tokio::test]
async fn shared_shard_lease_blocks_independent_writer_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history");
    let cluster = open(&path, true).await;
    let other_writer = open(&path, true).await;
    let created = create(&cluster, vec![]).await;
    let id = created["id"].as_str().unwrap();
    let first = prepare(&cluster, &mut json!({"conversation":id,"input":"winner"})).await;
    assert_eq!(
        turn(&cluster, &mut json!({"conversation":id}))
            .await
            .err()
            .unwrap()
            .status,
        409
    );
    let mut collision = json!({"conversation":id,"input":"loser"});
    let err = turn(&other_writer, &mut collision).await.err().unwrap();
    assert_eq!(
        (err.status, err.code.as_str()),
        (409, "conversation_busy")
    );
    assert_eq!(collision, json!({"conversation":id,"input":"loser"}));
    let other_conversation = create(&other_writer, vec![]).await;
    prepare(
        &other_writer,
        &mut json!({"conversation":other_conversation["id"]}),
    )
    .await;
    let complete = json!({"status":"completed","output":[{"role":"assistant","content":"won"}]});
    first.persist(&complete).await.unwrap();
    assert_eq!(first.persist(&complete).await.unwrap_err().status, 409);
    assert_eq!(
        turn(&other_writer, &mut collision)
            .await
            .err()
            .unwrap()
            .status,
        409
    );
    drop(first);

    let mut retry = json!({"conversation":id,"input":"retry","store":false});
    let mut stream = Events::new(prepare(&other_writer, &mut retry).await);
    assert_eq!(
        retry["input"],
        json!([{"role":"user","content":"winner"},
        {"role":"assistant","content":"won"},{"role":"user","content":"retry"}])
    );
    assert!(
        stream
            .feed(terminal("partial").as_bytes())
            .unwrap()
            .is_empty()
    );
    let tail = String::from_utf8(stream.finish().await.unwrap()).unwrap();
    assert!(tail.contains(id) && tail.contains("response.incomplete") && tail.contains("[DONE]"));
    drop(stream);
    let mut next = json!({"conversation":id});
    prepare(&cluster, &mut next).await;
    let mut expected = retry["input"].clone();
    expected
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"assistant","content":"partial"}));
    assert_eq!(next["input"], expected);
}

#[tokio::test]
async fn backend_reasoning_stays_on_wire_but_is_not_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let cluster = open(&dir.path().join("history"), true).await;
    let created = create(&cluster, vec![]).await;
    let id = created["id"].as_str().unwrap();
    let reasoning = json!({"type":"reasoning","id":"rs_1","encrypted_content":"opaque"});
    let assistant = json!({"type":"message","id":"msg_1","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"can replay","annotations":[]}]});
    let input = json!({"role":"user","content":"hello"});
    let mut body = json!({"conversation":id,"input":[input]});
    let mut stream = Events::new(prepare(&cluster, &mut body).await);
    let event = json!({"type":"response.completed","response":{"status":"completed",
        "output":[reasoning,assistant]}});
    let frame = format!("event: response.completed\ndata: {event}\n\n");
    assert!(stream.feed(frame.as_bytes()).unwrap().is_empty());
    let wire = String::from_utf8(stream.finish().await.unwrap()).unwrap();
    let data = wire
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap();
    let projected: Value = serde_json::from_str(data).unwrap();
    assert_eq!(projected["response"]["output"], event["response"]["output"]);
    drop(stream);
    let mut next = json!({"conversation":id});
    prepare(&cluster, &mut next).await;
    assert_eq!(next["input"], json!([input, assistant]));
}

#[tokio::test]
async fn failed_or_rejected_first_turn_does_not_pin_or_append() {
    let dir = tempfile::tempdir().unwrap();
    let cluster = open(&dir.path().join("history"), true).await;
    let created = create(&cluster, vec![]).await;
    let id = created["id"].as_str().unwrap();
    for mut bad in [
        json!({"conversation":{"id":id,"extra":true}}),
        json!({"conversation":id,"previous_response_id":"resp_old"}),
        json!({"conversation":id,"input":[{"type":"item_reference","id":"msg_1"}]}),
        json!({"conversation":id,"input":[{"role":"user","content":[{"type":"input_text","text":"a","file_id":"file_x"}]}]}),
        json!({"conversation":id,"input":[{"type":"function_call","call_id":"x","name":"f","arguments":"{"}]}),
    ] {
        let original = bad.clone();
        assert_eq!(turn(&cluster, &mut bad).await.err().unwrap().status, 400);
        assert_eq!(bad, original);
    }
    assert!(
        turn(&cluster, &mut json!({"conversation":null}))
            .await
            .unwrap()
            .is_none()
    );
    let first = prepare(
        &cluster,
        &mut json!({"conversation":id,"input":"discard me"}),
    )
    .await;
    first.persist(&json!({"status":"failed"})).await.unwrap();
    let invalid = json!({"status":"completed","output":[{"type":"message","role":"assistant",
        "content":[{"type":"output_text","text":"see file","annotations":[{"type":"file_citation","file_id":"file_x"}]}]}]});
    assert_eq!(first.persist(&invalid).await.unwrap_err().status, 502);
    let mut stream = Events::new(first);
    assert!(stream.feed(b"data: {").unwrap().is_empty());
    assert!(stream.finish().await.is_err());
    drop(stream);
    let mut next = json!({"conversation":id});
    let accepted =
        Turn::prepare_conversation(cluster.clone(), &mut next, "new-model", OWNER, SECOND)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(next["input"], json!([]));
    accepted
        .persist(&json!({"status":"completed","output":[]}))
        .await
        .unwrap();
    assert_eq!(
        turn(&cluster, &mut json!({"conversation":id}))
            .await
            .err()
            .unwrap()
            .status,
        404
    );
}

#[tokio::test]
async fn sliding_expiry_only_on_authorized_access_and_no_resurrection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history");
    let cluster = open(&path, true).await;
    let created = create(&cluster, vec![json!({"role":"user","content":"seed"})]).await;
    let id = created["id"].as_str().unwrap();
    async fn expires(cluster: &Cluster) -> f64 {
        cluster
            .with_local(|local| {
                local
                    .db
                    .query_row("SELECT expires FROM conversations", [], |r| r.get(0))
                    .map_err(ApiError::from)
            })
            .await
            .unwrap()
    }
    async fn set_expiry(cluster: &Cluster, expiry: f64) {
        cluster
            .with_local(move |local| {
                local
                    .db
                    .execute("UPDATE conversations SET expires=?", [expiry])
                    .map_err(ApiError::from)
            })
            .await
            .unwrap();
    }
    let short = now() + 120.;
    set_expiry(&cluster, short).await;
    assert_eq!(
        cluster
            .get_conversation(id, OTHER)
            .await
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(expires(&cluster).await, short);
    let start = now();
    cluster.get_conversation(id, OWNER).await.unwrap();
    assert!(expires(&cluster).await >= start + TTL);
    set_expiry(&cluster, short).await;
    let start = now();
    let pending = prepare(&cluster, &mut json!({"conversation":id})).await;
    assert!(lease_path(&path, id).is_file());
    assert!(expires(&cluster).await >= start + TTL);

    set_expiry(&cluster, 0.).await;
    assert_eq!(
        cluster
            .get_conversation(id, OWNER)
            .await
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(
        turn(&cluster, &mut json!({"conversation":id}))
            .await
            .err()
            .unwrap()
            .status,
        404
    );
    let complete = json!({"status":"completed","output":[]});
    assert_eq!(pending.persist(&complete).await.unwrap_err().status, 404);
    assert_eq!(expires(&cluster).await, 0.);
    cluster.local_call("cleanup", vec![]).await.unwrap();
    assert!(!lease_path(&path, id).exists());
    let count: (i64, i64) = cluster
        .with_local(|local| {
            local.db.query_row(
        "SELECT (SELECT count(*) FROM conversations),(SELECT count(*) FROM conversation_entries)",
        [], |r| Ok((r.get(0)?,r.get(1)?))).map_err(ApiError::from)
        })
        .await
        .unwrap();
    assert_eq!(count, (0, 0));
    assert_eq!(pending.persist(&complete).await.unwrap_err().status, 404);
}

#[tokio::test]
async fn byte_budget_rejects_append_atomically_and_requires_strict_local() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history");
    let cluster = open(&path, false).await;
    assert_eq!(
        cluster
            .create_conversation(OWNER, json!({}), vec![])
            .await
            .unwrap_err()
            .status,
        503
    );
    drop(cluster);
    let cluster = open(&path, true).await;
    let created = create(&cluster, vec![]).await;
    let id = created["id"].as_str().unwrap();
    let near_limit = (MAX_HISTORY - 4) as i64;
    cluster
        .with_local(move |local| {
            local
                .db
                .execute("UPDATE conversations SET bytes=?", [near_limit])
                .map_err(ApiError::from)
        })
        .await
        .unwrap();
    assert_eq!(
        turn(
            &cluster,
            &mut json!({"conversation":id,"input":"too large"})
        )
        .await
        .err()
        .unwrap()
        .status,
        413
    );
    let pending = prepare(&cluster, &mut json!({"conversation":id})).await;
    let response =
        json!({"status":"completed","output":[{"role":"assistant","content":"too large"}]});
    assert_eq!(pending.persist(&response).await.unwrap_err().status, 413);
    let state: (i64, i64, bool, i64) = cluster.with_local(|local| local.db.query_row(
        "SELECT revision,bytes,binding_scope IS NULL,(SELECT count(*) FROM conversation_entries) FROM conversations", [],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).map_err(ApiError::from)).await.unwrap();
    assert_eq!(state, (0, near_limit, true, 1));
}
