//! Native Messages on the real Rust listeners with a loopback upstream and temporary credentials.
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Uri},
};
use reqwest::{Client, Method, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    convert::Infallible,
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

const MESSAGES: &str = "/v1/messages";
const COUNT: &str = "/v1/messages/count_tokens";
const MODEL: &str = "glm-5.3-flash";
type Calls = Arc<Mutex<Vec<(Uri, HeaderMap, Value)>>>;

fn reply(path: &str) -> Value {
    match path {
        MESSAGES => json!({"id":"msg_fixture", "type":"message", "role":"assistant", "model":MODEL,
            "content":[{"type":"text","text":"native reply"}], "stop_reason":"end_turn",
            "usage":{"input_tokens":17,"output_tokens":2}}),
        COUNT => json!({"input_tokens":17}),
        _ => panic!("unexpected upstream path: {path}"),
    }
}

async fn upstream(
    State(calls): State<Calls>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    let response = reply(uri.path());
    calls.lock().unwrap().push((uri, headers, body));
    Json(response)
}

struct Gateway(Child, PathBuf);
impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        if std::thread::panicking() {
            eprintln!("{}", fs::read_to_string(&self.1).unwrap_or_default());
        }
    }
}

fn tls_client(root: &Path) -> Client {
    fs::write(root.join("cert.cnf"), "[req]\nprompt=no\ndistinguished_name=dn\nx509_extensions=ext\n[dn]\nCN=localhost\n[ext]\nsubjectAltName=IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n").unwrap();
    let result = Command::new("openssl")
        .current_dir(root)
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-config", "cert.cnf",
            "-keyout", "tls.key", "-out", "tls.crt",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let cert = reqwest::Certificate::from_pem(&fs::read(root.join("tls.crt")).unwrap()).unwrap();
    Client::builder()
        .no_proxy()
        .tls_built_in_root_certs(false)
        .add_root_certificate(cert)
        .timeout(Duration::from_secs(4))
        .build()
        .unwrap()
}

fn caller(key: &str, extra: Value) -> Value {
    let mut policy = json!({"listeners":["plain","tls"], "src_cidrs":["127.0.0.1/32"],
        "key_sha256":[hex::encode(Sha256::digest(key))]});
    policy
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    policy
}

async fn start(
    root: &Path,
    url: &str,
    client: &Client,
    max_inflight: Option<usize>,
) -> (Gateway, String, String, String) {
    start_with_moonshot(root, url, client, max_inflight, false).await
}

async fn start_with_moonshot(
    root: &Path,
    url: &str,
    client: &Client,
    max_inflight: Option<usize>,
    moonshot: bool,
) -> (Gateway, String, String, String) {
    let rules = json!({"model_routes":{MODEL:url}, "backend_bindings":{MODEL:{"target":"legacy",
        "namespace":"fixture", "profile":"official-first-v1", "version":"1",
        "endpoints":["messages","messages/count_tokens"], "upstream_api_key_env":"FIXTURE_UPSTREAM_KEY"}}});
    fs::write(root.join("rules.json"), rules.to_string()).unwrap();
    let acl = json!({"callers":{
        "old":caller("old", json!({})), "empty":caller("empty", json!({"paths":[]})),
        "chat":caller("chat", json!({"paths":["/v1/chat/completions"]})),
        "message":caller("message", json!({"paths":[MESSAGES], "models":[MODEL]})),
        "count":caller("count", json!({"paths":[COUNT]})),
        "plain":caller("plain", json!({"listeners":["plain"], "paths":[MESSAGES,COUNT]})),
        "source":caller("source", json!({"src_cidrs":["192.0.2.1/32"], "paths":[MESSAGES,COUNT]})),
        "no-model":caller("no-model", json!({"paths":[MESSAGES,COUNT], "models":[]}))
    }});
    fs::write(root.join("callers.json"), acl.to_string()).unwrap();
    fs::write(root.join("binding.key"), [7; 32]).unwrap();
    fs::create_dir(root.join("ledger")).unwrap();
    let sockets = [(); 3].map(|_| TcpListener::bind("127.0.0.1:0").unwrap());
    let [plain, tls, management] = sockets.each_ref().map(|s| s.local_addr().unwrap());
    drop(sockets);
    let log_path = root.join("gateway.log");
    let log = fs::File::create(&log_path).unwrap();
    let mut gateway = Gateway(
        Command::new(env!("CARGO_BIN_EXE_tokmo-gateway"))
            .env_clear()
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .current_dir(root)
            .envs([
                ("SHIM_HOST", "127.0.0.1"),
                ("SHIM_REQUIRE_UNIFIED_INGRESS", "1"),
                ("SHIM_INGRESS_CALLERS_PATH", "callers.json"),
                ("SHIM_RULES_PATH", "rules.json"),
                ("SHIM_BINDING_TENANT", "fixture"),
                ("SHIM_BINDING_KEY_FILE", "binding.key"),
                ("SHIM_TLS_CERT", "tls.crt"),
                ("SHIM_TLS_KEY", "tls.key"),
                ("SHIM_RUNTIME_THREADS", "2"),
                ("SHIM_LEDGER_DIR", "ledger"),
                ("SHIM_FAILURE_LOG_ENABLE", "0"),
                ("FIXTURE_UPSTREAM_KEY", "only-for-upstream"),
            ])
            .envs(max_inflight.map(|limit| ("SHIM_MAX_INFLIGHT", limit.to_string())))
            .env("SHIM_MOONSHOT_MESSAGES_PATH", if moonshot { "1" } else { "0" })
            .env("SHIM_PORT", plain.port().to_string())
            .env("SHIM_TLS_PORT", tls.port().to_string())
            .env("SHIM_MANAGEMENT_PORT", management.port().to_string())
            .spawn()
            .unwrap(),
        log_path,
    );
    let management = format!("http://{management}");
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            assert_eq!(
                gateway.0.try_wait().unwrap(),
                None,
                "gateway exited at startup"
            );
            if let Ok(health) = client.get(format!("{management}/shim_health")).send().await {
                let health = health.json::<Value>().await.unwrap();
                assert_eq!(health["runtime"], "rust");
                assert_eq!(health["max_inflight"], max_inflight.unwrap_or(12000));
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    (
        gateway,
        format!("http://{plain}"),
        format!("https://{tls}"),
        management,
    )
}

async fn send(client: &Client, base: &str, path: &str, key: &str, body: &Value) -> Response {
    let mut request = client
        .post(format!("{base}{path}?discard=fixture"))
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "fixture-beta")
        .header("x-forwarded-for", "192.0.2.1")
        .header("x-tenant-id", "spoofed");
    if !key.is_empty() {
        request = request.header("x-api-key", key);
    }
    request.json(body).send().await.unwrap()
}

async fn hidden(response: Response) {
    assert_eq!(response.status(), 404);
    assert!(!response.headers().contains_key("allow"));
    assert_eq!(
        response.headers()["x-request-id"],
        response.headers()["x-tokmo-request-id"]
    );
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn legacy_tls_auth_then_path_then_method() {
    let dir = tempfile::tempdir().unwrap();
    let client = tls_client(dir.path());
    let (_gateway, _, tls, _) = start(dir.path(), "http://127.0.0.1:1", &client, None).await;
    let mut ids = std::collections::HashSet::new();
    for (method, path, key, status, code, allow) in [
        ("GET", "/unknown", "", 403, "missing_caller_key", None),
        (
            "GET",
            "/v1/chat/completions",
            "invalid",
            403,
            "invalid_caller_key",
            None,
        ),
        (
            "OPTIONS",
            "/unknown",
            "source",
            403,
            "source_not_allowed",
            None,
        ),
        ("HEAD", "/v1/models", "", 403, "missing_caller_key", None),
        (
            "POST",
            "/v1/models",
            "plain",
            403,
            "listener_not_allowed",
            None,
        ),
        (
            "GET",
            "/v1/chat/completions",
            "empty",
            404,
            "path_not_allowed",
            None,
        ),
        ("HEAD", "/v1/models", "chat", 404, "path_not_allowed", None),
        (
            "OPTIONS",
            "/v1/responses",
            "chat",
            404,
            "path_not_allowed",
            None,
        ),
        ("GET", "/missing?x=1", "old", 404, "path_not_allowed", None),
        ("POST", "/v1/models/", "old", 404, "path_not_allowed", None),
        ("POST", "/shim_health", "", 403, "missing_caller_key", None),
        ("HEAD", "/shim_health", "old", 404, "path_not_allowed", None),
        (
            "GET",
            "/v1/chat/completions",
            "chat",
            405,
            "method_not_allowed",
            Some("POST"),
        ),
        (
            "OPTIONS",
            "/v1/responses",
            "old",
            405,
            "method_not_allowed",
            Some("POST"),
        ),
        (
            "HEAD",
            "/v1/models?x=1",
            "old",
            405,
            "method_not_allowed",
            Some("GET"),
        ),
        (
            "POST",
            "/v1/models",
            "old",
            405,
            "method_not_allowed",
            Some("GET"),
        ),
    ] {
        let mut req = client.request(
            Method::from_bytes(method.as_bytes()).unwrap(),
            format!("{tls}{path}"),
        );
        if !key.is_empty() {
            req = req.bearer_auth(key);
        }
        let res = req.send().await.unwrap();
        assert_eq!(res.status(), status, "{method} {path}");
        assert_eq!(
            res.headers().get("allow").map(|v| v.to_str().unwrap()),
            allow
        );
        let id = &res.headers()["x-tokmo-request-id"];
        assert_eq!(*id, res.headers()["x-request-id"]);
        assert!(uuid::Uuid::parse_str(id.to_str().unwrap()).is_ok());
        assert!(ids.insert(id.clone()));
        if method == "HEAD" {
            assert!(res.bytes().await.unwrap().is_empty());
        } else {
            let error = &res.json::<Value>().await.unwrap()["error"];
            assert_eq!(error["code"], code);
            assert_eq!(error["type"], "invalid_request_error");
        }
    }
    let health = client
        .get(format!("{tls}/shim_health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(
        health.headers()["x-request-id"],
        health.headers()["x-tokmo-request-id"]
    );
    assert_eq!(health.json::<Value>().await.unwrap(), json!({"ok":true}));
    assert_eq!(
        client
            .get(format!("{tls}/v1/models"))
            .bearer_auth("old")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

#[tokio::test]
async fn only_explicit_tls_paths_dispatch_to_native_messages() {
    let dir = tempfile::tempdir().unwrap();
    let client = tls_client(dir.path());
    let calls = Calls::default();
    let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", backend.local_addr().unwrap());
    let mock = Router::new()
        .fallback(axum::routing::post(upstream))
        .with_state(calls.clone());
    tokio::spawn(async move { axum::serve(backend, mock).await.unwrap() });
    let (_gateway, http, https, _) = start(dir.path(), &url, &client, None).await;

    for (path, allowed, other) in [(MESSAGES, "message", "count"), (COUNT, "count", "message")] {
        let mut body = json!({"model":MODEL, "system":"fixture system", "messages":[{"role":"user",
            "content":[{"type":"text", "text":"fixture prompt"}]}]});
        if path == MESSAGES {
            body["max_tokens"] = json!(20);
        }
        let before = calls.lock().unwrap().len();
        for key in [
            "", "invalid", "old", "empty", "chat", other, "plain", "source",
        ] {
            hidden(send(&client, &https, path, key, &body).await).await;
        }
        for (method, key) in [
            (Method::GET, ""),
            (Method::OPTIONS, allowed),
            (Method::HEAD, other),
        ] {
            hidden(
                client
                    .request(method, format!("{https}{path}"))
                    .bearer_auth(key)
                    .send()
                    .await
                    .unwrap(),
            )
            .await;
        }
        for key in ["empty", other] {
            let denied = send(&client, &http, path, key, &body).await;
            assert_eq!(denied.status(), 404);
            assert_eq!(denied.json::<Value>().await.unwrap()["type"], "error");
        }
        for base in [&http, &https] {
            let denied = send(&client, base, path, "no-model", &body).await;
            assert_eq!(denied.status(), 404);
            assert_eq!(denied.json::<Value>().await.unwrap()["type"], "error");
            if path == MESSAGES {
                let mut invalid = body.clone();
                invalid["thinking"] = json!({"type":"disabled"});
                let denied = send(&client, base, path, allowed, &invalid).await;
                assert_eq!(denied.status(), 400);
                assert_eq!(denied.json::<Value>().await.unwrap()["type"], "error");
            }
        }
        assert_eq!(
            calls.lock().unwrap().len(),
            before,
            "rejection reached upstream"
        );
        for (base, key) in [(&http, "old"), (&https, allowed)] {
            let response = send(&client, base, path, key, &body).await;
            assert_eq!(response.status(), 200);
            assert_eq!(response.json::<Value>().await.unwrap(), reply(path));
            let (uri, headers, wire) = calls.lock().unwrap().last().unwrap().clone();
            assert_eq!(uri.to_string(), path);
            for (field, value) in body.as_object().unwrap() {
                assert_eq!(&wire[field], value);
            }
            if path == COUNT {
                assert!(wire.get("max_tokens").is_none());
                assert!(wire.get("chat_template_kwargs").is_none());
            }
            assert_eq!(headers["authorization"], "Bearer only-for-upstream");
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            assert_eq!(headers["anthropic-beta"], "fixture-beta");
            for name in ["x-api-key", "x-forwarded-for", "x-tenant-id"] {
                assert!(!headers.contains_key(name));
            }
        }
        assert_eq!(calls.lock().unwrap().len(), before + 2);
    }
}

#[tokio::test]
async fn moonshot_alias_is_opt_in_and_reuses_native_messages_acl_and_body() {
    const ALIAS: &str = "/anthropic/v1/messages";
    let calls = Calls::default();
    let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", backend.local_addr().unwrap());
    let mock = Router::new()
        .fallback(axum::routing::post(upstream))
        .with_state(calls.clone());
    tokio::spawn(async move { axum::serve(backend, mock).await.unwrap() });
    let body = json!({"model":MODEL, "max_tokens":20,
        "messages":[{"role":"user","content":"Return the requested JSON."}],
        "output_config":{"effort":"low","format":{"type":"json_schema",
            "schema":{"type":"object","properties":{"ok":{"type":"boolean"}},
                "required":["ok"],"additionalProperties":false}}}});

    for enabled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let client = tls_client(dir.path());
        let (_gateway, http, https, _) =
            start_with_moonshot(dir.path(), &url, &client, None, enabled).await;
        if !enabled {
            for base in [&http, &https] {
                assert_eq!(send(&client, base, ALIAS, "message", &body).await.status(), 404);
            }
            assert!(calls.lock().unwrap().is_empty());
            continue;
        }
        for key in ["", "invalid", "old", "empty", "chat", "count", "plain", "source"] {
            hidden(send(&client, &https, ALIAS, key, &body).await).await;
        }
        for base in [&http, &https] {
            assert_eq!(send(&client, base, ALIAS, "no-model", &body).await.status(), 404);
            assert_eq!(send(&client, base, "/anthropic/v1/messages/count_tokens", "count", &body).await.status(), 404);
        }
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            hidden(client.request(method, format!("{https}{ALIAS}"))
                .bearer_auth("message").send().await.unwrap()).await;
        }
        assert!(calls.lock().unwrap().is_empty(), "denied alias reached upstream");
        for base in [&http, &https] {
            let response = send(&client, base, ALIAS, "message", &body).await;
            assert_eq!(response.status(), 200);
            assert_eq!(response.json::<Value>().await.unwrap(), reply(MESSAGES));
            let (uri, headers, wire) = calls.lock().unwrap().last().unwrap().clone();
            assert_eq!(uri.to_string(), MESSAGES);
            assert_eq!(wire["output_config"], body["output_config"]);
            assert_eq!(wire["messages"], body["messages"]);
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            assert_eq!(headers["authorization"], "Bearer only-for-upstream");
        }
    }
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn moonshot_alias_preserves_native_sse_and_inflight_lifetime() {
    let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", backend.local_addr().unwrap());
    let (streams, mut finishes) = mpsc::unbounded_channel();
    let mock = Router::new().route(MESSAGES, axum::routing::post(held_sse)).with_state(streams);
    tokio::spawn(async move { axum::serve(backend, mock).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let client = tls_client(dir.path());
    let (_gateway, http, https, management) =
        start_with_moonshot(dir.path(), &url, &client, Some(1), true).await;
    let body = json!({"model": MODEL, "max_tokens": 20, "stream": true,
        "messages": [{"role": "user", "content": "fixture prompt"}]});
    for base in [&http, &https] {
        let response = open_stream(send(&client, base, "/anthropic/v1/messages", "message", &body).await).await;
        wait_for_inflight(&client, &management, 1).await;
        finishes.try_recv().unwrap().send(()).unwrap();
        assert!(response.text().await.unwrap().contains("event: message_stop"));
        wait_for_inflight(&client, &management, 0).await;
    }
}

async fn held_sse(
    State(streams): State<mpsc::UnboundedSender<oneshot::Sender<()>>>,
) -> impl axum::response::IntoResponse {
    let (finish, held) = oneshot::channel();
    streams.send(finish).unwrap();
    let body = async_stream::stream! {
        yield Ok::<_, Infallible>(Bytes::from_static(
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\n",
        ));
        if held.await.is_ok() {
            yield Ok(Bytes::from_static(
                b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n\
                  event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ));
        }
    };
    (
        [("content-type", "text/event-stream")],
        Body::from_stream(body),
    )
}

async fn open_stream(mut response: Response) -> Response {
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert!(response.chunk().await.unwrap().is_some());
    response
}

fn metric(metrics: &str, name: &str) -> u64 {
    metrics
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find_map(|(key, value)| (key == name).then_some(value))
        .unwrap_or_else(|| panic!("missing metric {name}"))
        .parse()
        .unwrap()
}

async fn wait_for_inflight(client: &Client, management: &str, expected: u64) -> String {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let health: Value = client
                .get(format!("{management}/shim_health"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if health["inflight"] == expected {
                let metrics = client
                    .get(format!("{management}/metrics"))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                assert_eq!(metric(&metrics, "shim_inflight"), expected);
                return metrics;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("health did not report {expected} requests in flight"))
}

#[tokio::test]
async fn process_inflight_limit_and_sse_lifetime_across_listeners() {
    let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", backend.local_addr().unwrap());
    let (streams, mut finishes) = mpsc::unbounded_channel();
    let mock = Router::new()
        .route(MESSAGES, axum::routing::post(held_sse))
        .with_state(streams);
    tokio::spawn(async move { axum::serve(backend, mock).await.unwrap() });
    let body = json!({"model": MODEL, "max_tokens": 20, "stream": true,
        "messages": [{"role": "user", "content": "fixture prompt"}]});

    for limit in [0, 1] {
        let dir = tempfile::tempdir().unwrap();
        let client = tls_client(dir.path());
        let (_gateway, http, https, management) =
            start(dir.path(), &url, &client, Some(limit)).await;
        wait_for_inflight(&client, &management, 0).await;

        let first = open_stream(send(&client, &http, MESSAGES, "old", &body).await).await;
        let finish_first = finishes.try_recv().unwrap();
        wait_for_inflight(&client, &management, 1).await;

        let second = send(&client, &https, MESSAGES, "message", &body).await;
        let second = if limit == 0 {
            let second = open_stream(second).await;
            wait_for_inflight(&client, &management, 2).await;
            Some(second)
        } else {
            assert_eq!(second.status(), 429);
            assert_eq!(
                second.json::<Value>().await.unwrap()["error"]["type"],
                "rate_limit_error"
            );
            assert!(matches!(
                finishes.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            wait_for_inflight(&client, &management, 1).await;
            None
        };

        finish_first.send(()).unwrap();
        assert!(first.text().await.unwrap().contains("event: message_stop"));
        wait_for_inflight(&client, &management, u64::from(second.is_some())).await;

        let second = match second {
            Some(second) => second,
            None => open_stream(send(&client, &https, MESSAGES, "message", &body).await).await,
        };
        let _hold_upstream_open = finishes.try_recv().unwrap();
        wait_for_inflight(&client, &management, 1).await;
        drop(second);
        let metrics = wait_for_inflight(&client, &management, 0).await;
        assert_eq!(metric(&metrics, "shim_requests_started_total"), 2);
        assert_eq!(metric(&metrics, "shim_requests_completed_total"), 1);
        assert_eq!(metric(&metrics, "shim_requests_cancelled_total"), 1);
        assert_eq!(metric(&metrics, "shim_requests_failed_total"), 0);
        assert_eq!(
            metric(&metrics, "shim_capacity_rejected_total"),
            limit as u64
        );
    }
}
