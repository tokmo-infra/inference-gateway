use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokmo_gateway::history::{
    Cluster, Turn, parse_id,
    unix::{Authority, Config, Init},
};

#[tokio::test]
async fn unix_clients_keep_explicit_tcp_peer_routes_when_local_authority_is_down() {
    use axum::{Router, body::Bytes, extract::State, response::IntoResponse, routing::post};
    use tokmo_gateway::history::PEER_PATH;

    let tmp = tempfile::Builder::new()
        .prefix("tha-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let root = tmp.path();
    for name in ["a", "b"] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join(name))
            .unwrap();
    }
    let (a_socket, b_socket) = (root.join("a/s"), root.join("b/s"));
    let a = Authority::bind(config(a_socket.clone(), root.join("a/db"), Init::CreateNew))
        .await
        .unwrap();
    let mut b_config = config(b_socket.clone(), root.join("b/db"), Init::CreateNew);
    b_config.owner = "test62".into();
    let b = Authority::bind(b_config).await.unwrap();
    let (shutdown, stop) = tokio::sync::oneshot::channel();
    let a_task = tokio::spawn(a.serve_until(async {
        let _ = stop.await;
    }));
    let b_task = tokio::spawn(b.serve_until(std::future::pending()));
    let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b_url = format!("http://{}", peer.local_addr().unwrap());
    let connect = |socket, node: &str, peer_node: &str, url: String| {
        Cluster::new_unix(
            socket,
            node.into(),
            KEY.into(),
            Some(IDENTITY.into()),
            Some(peer_node.into()),
            Some(url),
            reqwest::Client::builder().no_proxy().build().unwrap(),
            true,
            false,
        )
    };
    let ca = connect(a_socket, OWNER, "test62", b_url).await.unwrap();
    let cb = connect(b_socket, "test62", OWNER, "http://127.0.0.1:1".into())
        .await
        .unwrap();
    let route = Router::new().route(PEER_PATH, post(|State(cluster): State<Arc<Cluster>>, headers: http::HeaderMap, body: Bytes| async move {
        match cluster.peer_request(&headers, &body).await {
            Ok(value) => axum::Json(value).into_response(),
            Err(e) => http::StatusCode::from_u16(e.status).unwrap().into_response(),
        }
    })).with_state(cb.clone());
    let peer_task = tokio::spawn(async move { axum::serve(peer, route).await.unwrap() });
    let scope = cb.contract_scope("binding/tenant-v1");
    let (root, _) = prepare(cb, None, &scope, "remote root").await;
    let terminal = json!({"status":"completed","output":[]});
    root.persist(&terminal).await.unwrap();
    shutdown.send(()).unwrap();
    a_task.await.unwrap().unwrap();
    assert_eq!(
        ca.allocate(None, &scope, MODEL).await.unwrap_err().code,
        "history_unavailable"
    );
    let (child, expanded) =
        prepare(ca.clone(), Some(&root.id), &scope, "remote continuation").await;
    assert_eq!(parse_id(&child.id), parse_id(&root.id));
    assert_eq!(expanded["input"][0]["content"], "remote root");
    child.persist(&terminal).await.unwrap();
    assert_eq!(
        ca.call("read", vec![json!(child.id), json!(scope), json!(MODEL)])
            .await
            .unwrap()[1]["content"],
        "remote continuation"
    );
    peer_task.abort();
    b_task.abort();
}

const OWNER: &str = "test61";
const CAPACITY: u64 = 128 << 20;
const MODEL: &str = "model";
const KEY: [u8; 32] = [73; 32];
const IDENTITY: [u8; 32] = [74; 32];

fn config(socket: PathBuf, directory: PathBuf, init: Init) -> Config {
    Config {
        socket,
        directory,
        owner: OWNER.into(),
        key: KEY.into(),
        identity_key: Some(IDENTITY.into()),
        capacity: CAPACITY,
        init,
    }
}
async fn connect(
    sock: &Path,
    owner: &str,
    key: &[u8],
    identity: &[u8],
) -> Result<Arc<Cluster>, tokmo_gateway::error::ApiError> {
    Cluster::new_unix(
        sock.to_path_buf(),
        owner.into(),
        key.into(),
        Some(identity.into()),
        Some("test62".into()),
        Some("http://127.0.0.1:1".into()),
        reqwest::Client::new(),
        true,
        false,
    )
    .await
}

fn cli(root: &Path, mode: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tokmo-history-authority"));
    cmd.arg(mode)
        .env("SHIM_HISTORY_AUTHORITY_SOCKET", root.join("run/s"))
        .env("SHIM_HISTORY_DIR", root.join("db"))
        .env("SHIM_HISTORY_NODE", OWNER)
        .env("SHIM_HISTORY_CLUSTER_KEY_FILE", root.join("key"))
        .env("SHIM_HISTORY_IDENTITY", "signed")
        .env("SHIM_HISTORY_IDENTITY_KEY_FILE", root.join("identity"))
        .env(
            "SHIM_HISTORY_AUTHORITY_CAPACITY_BYTES",
            CAPACITY.to_string(),
        );
    cmd
}

struct Process(Child);
impl Process {
    fn start(root: &Path) -> Self {
        Self(cli(root, "serve").stdout(Stdio::null()).spawn().unwrap())
    }
    async fn ready(&mut self, sock: &Path) -> Arc<Cluster> {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if let Ok(cluster) = connect(sock, OWNER, &KEY, &IDENTITY).await {
                    break cluster;
                }
                assert!(
                    self.0.try_wait().unwrap().is_none(),
                    "authority exited before handshake"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("authority handshake timed out")
    }
    fn stop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            self.0.kill().unwrap();
            self.0.wait().unwrap();
        }
    }
    async fn drain(&mut self) {
        assert_eq!(unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) }, 0);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    assert!(status.success());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn prepare(
    cluster: Arc<Cluster>,
    previous: Option<&str>,
    scope: &str,
    text: &str,
) -> (Turn, Value) {
    let mut body = json!({"input":text,"previous_response_id":previous});
    let turn = Turn::prepare(
        cluster,
        &mut body,
        MODEL,
        &http::HeaderMap::new(),
        Some(scope),
    )
    .await
    .unwrap()
    .unwrap();
    (turn, body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_gateway_generations_share_one_authority_with_backpressure_and_restart() {
    let tmp = tempfile::Builder::new()
        .prefix("tha-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let root = tmp.path();
    for name in ["run", "other"] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join(name))
            .unwrap();
    }
    let sock = root.join("run/s");
    let db = root.join("db");
    for (name, bytes) in [("key", KEY), ("identity", IDENTITY)] {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root.join(name))
            .unwrap()
            .write_all(&bytes)
            .unwrap();
    }
    assert!(!cli(root, "serve").output().unwrap().status.success());
    assert!(!db.exists(), "serve must not initialize storage");
    let init = cli(root, "init").output().unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    assert!(!sock.exists());
    assert!(!cli(root, "init").output().unwrap().status.success());
    let mut daemon = Process::start(root);
    let old = daemon.ready(&sock).await;
    let new = connect(&sock, OWNER, &KEY, &IDENTITY).await.unwrap();
    assert!(db.join(".history-authority-v1").exists());
    assert!(!db.join(".wg-channel-history-v1").exists());
    assert!(FileExt::try_lock_exclusive(&File::open(db.join("responses.lock")).unwrap()).is_err());
    assert!(
        Authority::bind(config(root.join("other/s"), db.clone(), Init::Existing))
            .await
            .is_err()
    );
    assert!(connect(&sock, "wrong", &KEY, &IDENTITY).await.is_err());
    assert!(connect(&sock, OWNER, &[9; 32], &IDENTITY).await.is_err());
    assert!(connect(&sock, OWNER, &KEY, &[9; 32]).await.is_err());
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(connect(&sock, OWNER, &KEY, &IDENTITY).await.is_err());
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();

    let scope = old.contract_scope("binding/tenant-v1");
    assert_eq!(scope, new.contract_scope("binding/tenant-v1"));
    let wrong = new.contract_scope("binding/another-tenant");
    let terminal = json!({"status":"completed","output":[{"role":"assistant","content":"ok"}]});
    let (parent, _) = prepare(old.clone(), None, &scope, "remember CEDAR").await;
    parent.persist(&terminal).await.unwrap();
    assert_eq!(parse_id(&parent.id).unwrap().0, OWNER);
    let parent = parent.id;
    assert_eq!(
        new.call("read", vec![json!(parent), json!(wrong), json!(MODEL)])
            .await
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(
        new.call(
            "read",
            vec![json!(parent), json!(scope), json!("another-model")]
        )
        .await
        .unwrap_err()
        .status,
        404
    );

    // Eight simultaneous requests per client plus shared daemon contention.
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let futures = (0..16).map(|i| {
        let cluster = if i % 2 == 0 { old.clone() } else { new.clone() };
        let (parent, scope, terminal, barrier) = (
            parent.clone(),
            scope.clone(),
            terminal.clone(),
            barrier.clone(),
        );
        async move {
            barrier.wait().await;
            let (turn, expanded) =
                prepare(cluster, Some(&parent), &scope, &format!("branch-{i}")).await;
            assert_eq!(expanded["input"][0]["content"], "remember CEDAR");
            assert_eq!(parse_id(&turn.id), parse_id(&parent));
            turn.persist(&terminal).await.unwrap();
            turn.id
        }
    });
    let children = tokio::time::timeout(
        Duration::from_secs(5),
        futures_util::future::join_all(futures),
    )
    .await
    .unwrap();
    assert_eq!(
        children
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        16
    );

    daemon.stop(); // Leave a socket inode behind, like an ungraceful service death.
    assert!(sock.exists());
    for cluster in [&old, &new] {
        let failure = cluster
            .call("read", vec![json!(parent), json!(scope), json!(MODEL)])
            .await
            .unwrap_err();
        assert_eq!(failure.code, "history_unavailable");
        // An unreachable peer is configured: local allocation must fail on the selected owner.
        assert_eq!(
            cluster
                .allocate(None, &scope, MODEL)
                .await
                .unwrap_err()
                .code,
            "history_unavailable"
        );
    }
    let mut wrong_key = config(root.join("other/s"), db.clone(), Init::Existing);
    wrong_key.identity_key = Some(vec![9; 32]);
    assert!(Authority::bind(wrong_key).await.is_err());
    assert!(
        Authority::bind(config(root.join("other/s"), db.clone(), Init::CreateNew))
            .await
            .is_err()
    );
    let mut daemon = Process::start(root);
    daemon.ready(&sock).await;
    for (i, child) in children.iter().enumerate() {
        let past = new
            .call("read", vec![json!(child), json!(scope), json!(MODEL)])
            .await
            .unwrap();
        assert_eq!(past[0]["content"], "remember CEDAR");
        assert_eq!(past[2]["content"], format!("branch-{i}"));
    }
    daemon.drain().await;
    assert!(
        !sock.exists(),
        "graceful daemon exit unlinks its own socket"
    );
    let conn = rusqlite::Connection::open_with_flags(
        db.join("responses.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM turns", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        17
    );
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM turns WHERE parent=?",
            [&parent],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        16
    );
}
