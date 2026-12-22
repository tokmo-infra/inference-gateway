use super::super::{Authority, Client, Config, Init, SLOTS};
use super::*;
use std::os::unix::fs::PermissionsExt;

fn req(op: &str, args: Vec<Value>) -> Request {
    Request {
        op: op.into(),
        args,
    }
}
fn key(i: usize) -> Value {
    json!(format!("{i:064x}"))
}

#[tokio::test]
async fn uds_hints_bypass_history_lock_and_client_slots() {
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let config = Config {
        socket: dir.path().join("s"),
        directory: dir.path().join("db"),
        owner: "test".into(),
        key: vec![1; 32],
        identity_key: None,
        capacity: 8 << 20,
        init: Init::CreateNew,
    };
    let client = Client::new(
        config.socket.clone(),
        config.owner.clone(),
        &config.key,
        None,
    )
    .unwrap();
    let authority = Authority::bind(config).await.unwrap();
    let store = authority.store.clone();
    let slots = authority.hints.slots.clone();
    let (stop, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(authority.serve_until(async { rx.await.unwrap() }));
    let lock = store.lock().await;
    let ordinary = client.slots.acquire_many(SLOTS as u32).await.unwrap();
    assert_eq!(client.call("reasoning_cap", vec![]).await.unwrap(), 1);
    assert_eq!(
        client
            .call("reasoning_put", vec![json!([key(1), "rs.A_0:-"])])
            .await
            .unwrap(),
        true
    );
    assert_eq!(
        client
            .call("reasoning_get", vec![key(1), key(2), key(1)])
            .await
            .unwrap(),
        json!(["rs.A_0:-", null, "rs.A_0:-"])
    );
    drop(ordinary);
    drop(lock);
    let _saturated = slots.acquire_many(HINT_SLOTS as u32).await.unwrap();
    assert_eq!(
        client
            .call("reasoning_get", vec![key(1)])
            .await
            .unwrap_err()
            .status,
        503
    );
    assert_eq!(client.call("hello", vec![]).await.unwrap(), 1);
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[test]
fn validates_whole_batch_and_preserves_last_put_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let open = |create| {
        let history = LocalHistory::open_inner(&path, 8 << 20, true, create).unwrap();
        Hints::new(&history, 8 << 20)
    };
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let hints = open(true);
    let put = |id: &str| json!([key(1), id]);
    assert!(hints.call(req("reasoning_cap", vec![key(1)])).is_err());
    assert!(hints.call(req("reasoning_get", vec![])).is_err());
    assert!(hints.call(req("reasoning_get", vec![key(1); 129])).is_err());
    assert!(
        hints
            .call(req("reasoning_get", vec![json!("A".repeat(64))]))
            .is_err()
    );
    hints
        .call(req("reasoning_put", vec![put("old"), put("new")]))
        .unwrap();
    for bad in [put(""), put("/"), put(&"x".repeat(129)), key(0)] {
        assert!(
            hints
                .call(req("reasoning_put", vec![put("bad"), bad]))
                .is_err()
        );
    }
    drop(hints);
    let hints = open(false);
    assert_eq!(
        hints.call(req("reasoning_get", vec![key(1)])).unwrap(),
        json!(["new"])
    );
    drop(hints);
    fs::write(path.join(FILE), b"not a database").unwrap();
    assert_eq!(
        open(false)
            .call(req("reasoning_get", vec![key(1)]))
            .unwrap(),
        json!([null])
    );
}

#[test]
fn pressure_evicts_one_cold_slice_and_respects_combined_quota() {
    let dir = tempfile::tempdir().unwrap();
    let capacity = 8 << 20;
    let history = LocalHistory::open(&dir.path().join("db"), capacity, 0.).unwrap();
    let limit = |db: &Connection| {
        db.query_row("PRAGMA max_page_count", [], |r| r.get::<_, u32>(0))
            .unwrap() as u64
    };
    let original = limit(&history.db);
    let hints = Hints::new(&history, capacity);
    assert_eq!(original - limit(&history.db), capacity / 8 / PAGE);
    let pages = data_budget(hints.budget, PAGE) / PAGE;
    let used = || {
        let guard = hints.db.blocking_lock();
        let db = guard.as_ref().unwrap();
        assert_eq!(limit(db), pages);
        pragma(db, "PRAGMA page_count").unwrap() - pragma(db, "PRAGMA freelist_count").unwrap()
    };
    let mut next = 0;
    while used() * 5 < pages * 4 {
        assert!(next < 10000);
        let args = (next..next + BATCH)
            .map(|i| json!([key(i), "x".repeat(128)]))
            .collect();
        hints.call(req("reasoning_put", args)).unwrap();
        next += BATCH;
        if next == 2 * BATCH {
            hints
                .call(req("reasoning_put", vec![json!([key(0), "refreshed"])]))
                .unwrap();
        }
    }
    // Ordinary puts no longer delete entries on the request's behalf.
    hints
        .call(req("reasoning_put", vec![json!([key(next), "latest"])]))
        .unwrap();
    assert_eq!(
        hints.call(req("reasoning_get", vec![key(1)])).unwrap(),
        json!(["x".repeat(128)])
    );
    let mut pass = None;
    let start = used();
    let held = hints.db.blocking_lock();
    assert_eq!(hints.reclaim(&mut pass).unwrap(), MAINTENANCE_STEP);
    assert!(pass.is_none());
    drop(held);
    hints.reclaim(&mut pass).unwrap();
    assert!(pass.is_some());
    assert_eq!(
        hints
            .call(req("reasoning_get", vec![key(1), key(BATCH + 1)]))
            .unwrap(),
        json!([null, "x".repeat(128)])
    );
    hints
        .call(req("reasoning_put", vec![json!([key(BATCH + 1), "warm"])]))
        .unwrap();
    for _ in 0..100 {
        if pass.is_none() {
            break;
        }
        hints.reclaim(&mut pass).unwrap();
    }
    assert!(pass.is_none());
    let freed = start - used();
    assert!(
        (pages.div_ceil(5)..=pages.div_ceil(5) + 10).contains(&freed),
        "{freed}/{pages}"
    );
    let ids = hints
        .call(req(
            "reasoning_get",
            vec![key(BATCH + 1), key(2 * BATCH), key(next)],
        ))
        .unwrap();
    assert_eq!(ids, json!(["warm", null, "latest"]));
    assert_eq!(limit(&history.db), original - capacity / 8 / PAGE);
}

#[test]
fn default_split_retains_both_stores_after_upgrade_and_restart() {
    use crate::history::{DEFAULT_CAPACITY, make_id};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let id = make_id("a", &"a".repeat(32));
    let read = [json!(id), json!("scope"), json!("model")];
    {
        let mut db = LocalHistory::open(&path, 512 << 20, 0.).unwrap();
        let old = Hints::new(&db, 512 << 20);
        assert_eq!(old.budget, 64 << 20);
        old.call(req("reasoning_put", vec![json!([key(9), "original"])]))
            .unwrap();
        db.dispatch(
            "write",
            &[
                json!(id),
                json!("scope"),
                json!("model"),
                Value::Null,
                json!(["input"]),
                json!([]),
            ],
        )
        .unwrap();
    }
    for _ in 0..2 {
        let mut db = LocalHistory::open_inner(&path, DEFAULT_CAPACITY, true, false).unwrap();
        let hints = Hints::new(&db, DEFAULT_CAPACITY);
        assert_eq!(hints.budget, 4 << 30);
        assert_eq!(
            pragma(&db.db, "PRAGMA max_page_count").unwrap() * PAGE,
            31 << 30
        );
        let writer = hints.db.blocking_lock();
        let pages = pragma(writer.as_ref().unwrap(), "PRAGMA max_page_count").unwrap();
        assert_eq!(pages * PAGE, (4 << 30) - (256 << 20));
        assert!(fs::metadata(path.join(FILE)).unwrap().len() < 1 << 20);
        assert_eq!(
            hints.call(req("reasoning_get", vec![key(9)])).unwrap(),
            json!(["original"])
        );
        assert!(db.dispatch("read", &read).is_ok());
        db.dispatch("cleanup", &[]).unwrap();
        assert!(db.dispatch("read", &read).is_ok());
    }
}

#[test]
fn nearly_full_legacy_history_keeps_its_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let history = LocalHistory::open(&path, 8 << 20, 0.).unwrap();
    let pages: u32 = history
        .db
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    drop(history);
    let capacity = (u64::from(pages) + 8) * PAGE * 8 / 7;
    let history = LocalHistory::open_inner(&path, capacity, true, false).unwrap();
    let hints = Hints::new(&history, capacity);
    assert_eq!(
        hints.call(req("reasoning_cap", vec![])).unwrap_err().status,
        503
    );
    assert!(!path.join(FILE).exists());
    assert!(crate::history::retention::can_allocate(&history.db).unwrap());
}

#[test]
fn restart_while_history_is_reclaiming_keeps_existing_hints() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let capacity = 8 << 20;
    {
        let history = LocalHistory::open(&path, capacity, 0.).unwrap();
        let hints = Hints::new(&history, capacity);
        hints
            .call(req("reasoning_put", vec![json!([key(42), "rs_keep"])]))
            .unwrap();
        let limit = pragma(&history.db, "PRAGMA max_page_count").unwrap();
        history
            .db
            .execute(
                "CREATE TABLE legacy AS SELECT zeroblob(?) AS payload",
                [(limit * PAGE * 92 / 100) as i64],
            )
            .unwrap();
    }
    let history = LocalHistory::open_inner(&path, capacity, true, false).unwrap();
    let hints = Hints::new(&history, capacity);
    assert_eq!(hints.budget, capacity / 8);
    assert_eq!(
        hints.call(req("reasoning_get", vec![key(42)])).unwrap(),
        json!(["rs_keep"])
    );
    assert!(
        pragma(&history.db, "PRAGMA max_page_count").unwrap() * PAGE + hints.budget
            <= capacity * 7 / 8
    );
    assert!(
        history
            .db
            .query_row("SELECT length(payload) FROM legacy", [], |r| r
                .get::<_, i64>(0))
            .unwrap()
            > 0
    );
}

#[test]
fn partial_hint_budget_leaves_legacy_writer_room() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let capacity = 2 << 20;
    let history = LocalHistory::open(&path, capacity, 0.).unwrap();
    let max = pragma(&history.db, "PRAGMA max_page_count").unwrap();
    let used = pragma(&history.db, "PRAGMA page_count").unwrap();
    // Full reservation would push history through 80% on the next write.
    let fill = ((max - used - 160) * PAGE) as i64;
    history
        .db
        .execute(
            "CREATE TABLE legacy AS SELECT zeroblob(?) AS payload",
            [fill],
        )
        .unwrap();
    drop(history);
    let history = LocalHistory::open_inner(&path, capacity, true, false).unwrap();
    let hints = Hints::new(&history, capacity);
    assert!(hints.budget > 0 && hints.budget < capacity / 8);
    assert_eq!(hints.call(req("reasoning_cap", vec![])).unwrap(), 1);
    history
        .db
        .execute("INSERT INTO legacy VALUES(zeroblob(65536))", [])
        .unwrap();
    assert!(crate::history::retention::can_allocate(&history.db).unwrap());
    assert!(
        pragma(&history.db, "PRAGMA page_count").unwrap() * 5
            < pragma(&history.db, "PRAGMA max_page_count").unwrap() * 4
    );
}

#[test]
fn pinned_wal_stops_hint_writes_without_blocking_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let history = LocalHistory::open(&path, 32 << 20, 0.).unwrap();
    let hints = Hints::new(&history, 32 << 20);
    let put = |i| hints.call(req("reasoning_put", vec![json!([key(i), "rs1"])]));
    put(0).unwrap();
    let other = Connection::open(path.join(FILE)).unwrap();
    other
        .execute_batch("BEGIN; SELECT * FROM hints LIMIT 1;")
        .unwrap();
    assert!((1..300).any(|i| put(i).is_err()));
    let bytes: u64 = fs::read_dir(path)
        .unwrap()
        .flatten()
        .filter(|f| f.file_name().to_string_lossy().starts_with(FILE))
        .map(|f| f.metadata().unwrap().len())
        .sum();
    assert!(bytes <= hints.budget);
    assert!(crate::history::retention::can_allocate(&history.db).unwrap());
    other.execute_batch("ROLLBACK").unwrap();
    put(301).unwrap();
    assert_eq!(
        hints.call(req("reasoning_get", vec![key(301)])).unwrap(),
        json!(["rs1"])
    );
}

#[test]
fn get_works_in_query_only_mode_without_touching_rows() {
    let dir = tempfile::tempdir().unwrap();
    let history = LocalHistory::open(&dir.path().join("db"), 8 << 20, 0.).unwrap();
    let hints = Hints::new(&history, 8 << 20);
    hints
        .call(req("reasoning_put", vec![json!([key(1), "candidate"])]))
        .unwrap();
    let _writer_busy = hints.db.blocking_lock();
    let changes = hints
        .reader
        .blocking_lock()
        .as_ref()
        .unwrap()
        .total_changes();
    assert_eq!(
        hints
            .call(req("reasoning_get", vec![key(1), key(2)]))
            .unwrap(),
        json!(["candidate", null])
    );
    assert_eq!(
        hints
            .reader
            .blocking_lock()
            .as_ref()
            .unwrap()
            .total_changes(),
        changes
    );
}

#[test]
fn existing_page_sizes_bound_both_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let capacity = 8 << 20;
    drop(LocalHistory::open(&path, capacity, 0.).unwrap());
    for name in ["responses.sqlite3", FILE] {
        let file = path.join(name);
        private_file(&file, true, true, false).unwrap();
        Connection::open(file)
            .unwrap()
            .execute_batch("PRAGMA page_size=8192; VACUUM;")
            .unwrap();
    }
    let history = LocalHistory::open_inner(&path, capacity, true, false).unwrap();
    let hints = Hints::new(&history, capacity);
    let guard = hints.db.blocking_lock();
    let db = guard.as_ref().unwrap();
    assert_eq!(pragma(db, "PRAGMA page_size").unwrap(), 8192);
    assert_eq!(
        pragma(&history.db, "PRAGMA max_page_count").unwrap() * 8192 + hints.budget,
        capacity * 7 / 8
    );
    assert_eq!(
        pragma(db, "PRAGMA max_page_count").unwrap(),
        hints.budget * 2 / 5 / 8192
    );
}
