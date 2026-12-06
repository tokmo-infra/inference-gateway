//! Native Messages on the real Rust listeners with a loopback upstream and temporary credentials.
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, Uri},
};
use reqwest::{Client, Method, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{Arc, Mutex},
    time::Duration,
};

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

async fn start(root: &Path, url: &str, client: &Client) -> (Gateway, String, String) {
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
            .env("SHIM_PORT", plain.port().to_string())
            .env("SHIM_TLS_PORT", tls.port().to_string())
            .env("SHIM_MANAGEMENT_PORT", management.port().to_string())
            .spawn()
            .unwrap(),
        log_path,
    );
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            assert_eq!(
                gateway.0.try_wait().unwrap(),
                None,
                "gateway exited at startup"
            );
            if let Ok(health) = client
                .get(format!("http://{management}/shim_health"))
                .send()
                .await
            {
                assert_eq!(health.json::<Value>().await.unwrap()["runtime"], "rust");
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    (gateway, format!("http://{plain}"), format!("https://{tls}"))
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
    let (_gateway, _, tls) = start(dir.path(), "http://127.0.0.1:1", &client).await;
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
    let (_gateway, http, https) = start(dir.path(), &url, &client).await;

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
