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
const DS: &str = "deepseek-v4.1-flash-1017";
const DS_ALIAS: &str = "deepseek-4.1-flash";
const DS_LEGACY: &str = "fixture-deepseek-legacy";
const CHAT: &str = "/v1/chat/completions";
const BETA: &str = "/beta/chat/completions";
const RESPONSES: &str = "/v1/responses";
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
    start_fixture(root, url, client, max_inflight, false, false).await
}

async fn start_with_moonshot(
    root: &Path,
    url: &str,
    client: &Client,
    max_inflight: Option<usize>,
    moonshot: bool,
) -> (Gateway, String, String, String) {
    start_fixture(root, url, client, max_inflight, false, moonshot).await
}

async fn start_fixture(
    root: &Path,
    url: &str,
    client: &Client,
    max_inflight: Option<usize>,
    ds41: bool,
    moonshot: bool,
) -> (Gateway, String, String, String) {
    let mut rules = json!({"model_routes":{MODEL:url}, "backend_bindings":{MODEL:{"target":"legacy",
        "namespace":"fixture", "profile":"official-first-v1", "version":"1",
        "endpoints":["messages","messages/count_tokens"], "upstream_api_key_env":"FIXTURE_UPSTREAM_KEY"}}});
    let mut acl = json!({"callers":{
        "old":caller("old", json!({})), "empty":caller("empty", json!({"paths":[]})),
        "chat":caller("chat", json!({"paths":["/v1/chat/completions"]})),
        "message":caller("message", json!({"paths":[MESSAGES], "models":[MODEL]})),
        "count":caller("count", json!({"paths":[COUNT]})),
        "plain":caller("plain", json!({"listeners":["plain"], "paths":[MESSAGES,COUNT]})),
        "source":caller("source", json!({"src_cidrs":["192.0.2.1/32"], "paths":[MESSAGES,COUNT]})),
        "no-model":caller("no-model", json!({"paths":[MESSAGES,COUNT], "models":[]}))
    }});
    if ds41 {
        rules["model_routes"][DS] = json!(url);
        rules["model_routes"][DS_LEGACY] = json!(url);
        rules["model_alias"] = json!({DS_ALIAS:DS});
        rules["backend_bindings"][DS] = json!({"target":"dynamo-contract", "namespace":"ds41",
            "profile":"performance-default-v1", "version":"20261205-t01",
            "endpoints":["chat/completions","responses"], "measured_usage":true,
            "responses_history":"shim", "upstream_api_key_env":"FIXTURE_UPSTREAM_KEY"});
        rules["backend_bindings"][DS_LEGACY] = json!({"target":"legacy", "namespace":"ds41-old",
            "model_family":"deepseek", "profile":"fixture", "version":"1",
            "endpoints":["chat/completions"], "upstream_api_key_env":"FIXTURE_UPSTREAM_KEY"});
        acl["callers"]["lan"] = json!({"listeners":["plain"], "src_cidrs":["127.0.0.1/32"],
            "plain_source_compat":true, "paths":[CHAT], "models":[DS]});
        acl["callers"]["responses"] =
            caller("responses", json!({"paths":[RESPONSES],"models":[DS]}));
        acl["callers"]["forward-only"] = caller("forward-only", json!({"paths":[CHAT,"/v1/models"],"models":["model-test-1"]}));
        acl["callers"]["chat-no-model"] =
            caller("chat-no-model", json!({"paths":[CHAT],"models":[]}));
        // The direct LAN grant must not overlap another Plain caller.
        for (name, policy) in acl["callers"].as_object_mut().unwrap() {
            match name.as_str() {
                "lan" => (),
                "plain" => policy["src_cidrs"] = json!(["192.0.2.1/32"]),
                _ => policy["listeners"] = json!(["tls"]),
            }
        }
    }
    fs::write(root.join("rules.json"), rules.to_string()).unwrap();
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
            .envs(root.join("ring.json").is_file().then_some((
                "SHIM_RESPONSES_REASONING_KEYRING_FILE", "ring.json",
            )))
            .envs(root.join("forwarding.json").is_file().then(|| ("SHIM_MODEL_FORWARDING_FILE",root.join("forwarding.json"))))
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
        ("GET", BETA, "", 403, "missing_caller_key", None),
        ("HEAD", BETA, "invalid", 403, "invalid_caller_key", None),
        ("OPTIONS", BETA, "empty", 404, "path_not_allowed", None),
        ("GET", BETA, "chat", 405, "method_not_allowed", Some("POST")),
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

async fn ds41_upstream(
    State(calls): State<Calls>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl axum::response::IntoResponse {
    use axum::response::IntoResponse;
    use tokmo_gateway::protocol::stream::encode_event;

    let path = uri.path().to_owned();
    calls.lock().unwrap().push((uri, headers, body.clone()));
    let function = json!({"name":"lookup", "arguments":"{\"city\":\"Shenzhen\"}"});
    let sse = |events: Vec<(&str, Value)>| {
        let bytes: Vec<u8> = events
            .iter()
            .flat_map(|(kind, value)| encode_event(kind, value))
            .collect();
        ([("content-type", "text/event-stream")], bytes).into_response()
    };
    if path == RESPONSES {
        let output = if body["tool_choice"] == "required" {
            json!([{"type":"function_call","name":function["name"],"arguments":function["arguments"],"call_id":"call_fixture"}])
        } else {
            json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}])
        };
        let final_response = json!({"id":"resp_fixture","object":"response","status":"completed",
            "store":false,"previous_response_id":null,"temperature":body["temperature"],"top_p":body["top_p"],
            "reasoning":{"effort":body["reasoning"]["effort"],"summary":"auto"},"output":output,
            "usage":{"input_tokens":4,"input_tokens_details":{"cached_tokens":0},"output_tokens":2,"total_tokens":6}});
        if body["stream"] == true {
            let mut early = final_response.clone();
            early["status"] = json!("in_progress");
            early["usage"] = Value::Null;
            early["reasoning"] = Value::Null;
            return sse(vec![
                (
                    "response.created",
                    json!({"type":"response.created","response":early}),
                ),
                (
                    "response.completed",
                    json!({"type":"response.completed","response":final_response}),
                ),
            ]);
        }
        return Json(final_response).into_response();
    }
    if path != CHAT || body["messages"][0]["content"] == "html fixture" {
        return ([("content-type", "text/html")], "<html>console</html>").into_response();
    }
    let usage = json!({"prompt_tokens":4,"prompt_tokens_details":{"cached_tokens":0},"completion_tokens":2,"total_tokens":6});
    if body["stream"] == true {
        return sse(vec![
            (
                "",
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_fixture","type":"function","function":{"name":"lookup","arguments":"{\"city\":"}}]}}]}),
            ),
            (
                "",
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"Shenzhen\"}"}}]},"finish_reason":"tool_calls"}]}),
            ),
            ("", json!({"choices":[],"usage":usage})),
            ("", json!("[DONE]")),
        ]);
    }
    Json(json!({"id":"chat_fixture","choices":[{"index":0,"finish_reason":"tool_calls",
        "message":{"role":"assistant","tool_calls":[{"id":"call_fixture","type":"function","function":function}]}}],
        "usage":usage})).into_response()
}

#[tokio::test]
async fn protocol_compat_hot_reloads_on_the_same_tls_listener() {
    let dir = tempfile::tempdir().unwrap();
    let client = tls_client(dir.path());
    let calls = Calls::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mock = Router::new()
        .fallback(axum::routing::post(ds41_upstream))
        .with_state(calls.clone());
    let backend = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let (mut gateway, _, https, _) =
        start_fixture(dir.path(), &origin, &client, None, true, false).await;
    let request = json!({"model":DS_ALIAS,"messages":[{"role":"user","content":"fixture"}],
        "functions":[{"name":"lookup"}],"function_call":{"name":"lookup"}});
    let accepted = send(&client, &https, CHAT, "chat", &request).await;
    assert_eq!(accepted.status(), 200);
    assert_eq!(accepted.json::<Value>().await.unwrap()["choices"][0]["finish_reason"], "function_call");
    assert!(calls.lock().unwrap().last().unwrap().2.get("functions").is_none());

    let path = dir.path().join("rules.json");
    let temp = dir.path().join("rules.next");
    let mut rules: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for enabled in [false, true] {
        rules["backend_bindings"][DS]["protocol_compat"] = json!(enabled);
        fs::write(&temp, serde_json::to_vec(&rules).unwrap()).unwrap();
        fs::rename(&temp, &path).unwrap();
        tokio::time::timeout(Duration::from_secs(9), async {
            loop {
                let reply = send(&client, &https, CHAT, "chat", &request).await;
                assert_eq!(reply.status(), 200);
                let reply = reply.json::<Value>().await.unwrap();
                if reply["choices"][0]["finish_reason"] == if enabled { "function_call" } else { "tool_calls" } {
                    assert_eq!(calls.lock().unwrap().last().unwrap().2.get("functions").is_none(), enabled);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.expect("rules did not reload");
        assert!(gateway.0.try_wait().unwrap().is_none());
        assert_eq!(send(&client, &https, CHAT, "chat-no-model", &request).await.status(), 404);
    }
    backend.abort();
}

#[tokio::test]
async fn deepseek_compatibility_uses_the_62_tls_and_lan_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let client = tls_client(dir.path());
    let calls = Calls::default();
    let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", backend.local_addr().unwrap());
    let mock = Router::new()
        .fallback(axum::routing::post(ds41_upstream))
        .with_state(calls.clone());
    let backend = tokio::spawn(async move { axum::serve(backend, mock).await.unwrap() });
    let (_gateway, http, https, _) = start_fixture(dir.path(), &url, &client, None, true, false).await;
    let mut prefix = json!({"model":DS_ALIAS,"messages":[{"role":"user","content":"Hello"},
        {"role":"assistant","content":"prefix","prefix":true}]});
    for (key, status, code) in [
        ("", 403, "missing_caller_key"),
        ("invalid", 403, "invalid_caller_key"),
        ("source", 403, "source_not_allowed"),
        ("plain", 403, "listener_not_allowed"),
        ("responses", 404, "path_not_allowed"),
        ("chat-no-model", 404, "model_not_found"),
    ] {
        let res = send(&client, &https, BETA, key, &prefix).await;
        assert_eq!(res.status(), status, "{key}");
        assert!(!res.headers().contains_key("allow"));
        assert_eq!(res.json::<Value>().await.unwrap()["error"]["code"], code);
    }
    prefix["model"] = json!(DS_LEGACY);
    assert_eq!(
        send(&client, &https, BETA, "chat", &prefix).await.status(),
        404
    );
    prefix["model"] = json!(DS_ALIAS);
    prefix["messages"][0]["prefix"] = json!(true);
    let bad = send(&client, &https, BETA, "chat", &prefix).await;
    assert_eq!(bad.status(), 400);
    assert_eq!(
        bad.json::<Value>().await.unwrap()["error"]["param"],
        "messages[0].prefix"
    );
    prefix["messages"][0]
        .as_object_mut()
        .unwrap()
        .remove("prefix");
    let query = client
        .post(format!("{http}{BETA}?cache_salt=blocked"))
        .json(&prefix)
        .send()
        .await
        .unwrap();
    assert_eq!(query.status(), 400);
    assert_eq!(
        query.json::<Value>().await.unwrap()["error"]["param"],
        "query"
    );
    assert!(calls.lock().unwrap().is_empty());

    for (base, key, target) in [
        (&https, "chat", CHAT.to_owned()),
        (&http, "", format!("{CHAT}?discard=fixture")),
    ] {
        let res = send(&client, base, BETA, key, &prefix).await;
        assert_eq!(res.status(), 200);
        let reply = res.json::<Value>().await.unwrap();
        assert_eq!(reply["id"], "chat_fixture");
        assert_eq!(reply["choices"][0]["finish_reason"], "tool_calls");
        let (uri, headers, body) = calls.lock().unwrap().last().unwrap().clone();
        assert_eq!(uri.to_string(), target);
        assert_eq!(headers["authorization"], "Bearer only-for-upstream");
        assert!(!headers.contains_key("x-api-key"));
        assert_eq!(body["model"], DS);
        assert_eq!(body["continue_final_message"], true);
        assert_eq!(body["add_generation_prompt"], false);
        assert!(body["messages"][1].get("prefix").is_none());
        assert_eq!(body["messages"][1]["content"], "prefix");
    }
    let mut html = prefix.clone();
    html["messages"][0]["content"] = json!("html fixture");
    assert_eq!(
        send(&client, &https, BETA, "chat", &html).await.status(),
        502
    );

    let mut legacy = json!({"model":DS,"functions":[{"name":"lookup","parameters":{"type":"object"}}],
        "function_call":{"name":"lookup"},"messages":[{"role":"user","content":"Hello"},
            {"role":"assistant","function_call":{"name":"lookup","arguments":"{}"}},
            {"role":"function","name":"lookup","content":"previous result"}]});
    for streamed in [false, true] {
        legacy["stream"] = json!(streamed);
        let res = send(&client, &https, CHAT, "chat", &legacy).await;
        assert_eq!(res.status(), 200);
        if streamed {
            let sse = res.text().await.unwrap();
            assert!(!sse.contains("\"tool_calls\""), "{sse}");
            assert!(sse.ends_with("data: [DONE]\n\n"), "{sse}");
            let frames = sse_values(&sse);
            let fragments = frames
                .iter()
                .filter_map(|v| v["choices"][0]["delta"]["function_call"]["arguments"].as_str())
                .collect::<String>();
            assert_eq!(
                serde_json::from_str::<Value>(&fragments).unwrap(),
                json!({"city":"Shenzhen"})
            );
            assert_eq!(
                frames.last().unwrap()["choices"][0]["finish_reason"],
                "function_call"
            );
            assert_eq!(frames.last().unwrap()["usage"]["total_tokens"], 6);
        } else {
            let body = res.json::<Value>().await.unwrap();
            assert_eq!(
                body["choices"][0]["message"]["function_call"]["name"],
                "lookup"
            );
            assert!(body["choices"][0]["message"].get("tool_calls").is_none());
            assert_eq!(body["choices"][0]["finish_reason"], "function_call");
        }
        let wire = calls.lock().unwrap().last().unwrap().2.clone();
        assert!(wire.get("functions").is_none() && wire.get("function_call").is_none());
        assert_eq!(wire["tool_choice"]["function"]["name"], "lookup");
        assert_eq!(wire["tools"][0]["function"], legacy["functions"][0]);
        assert_eq!(wire["parallel_tool_calls"], false);
        assert_eq!(wire["messages"][2]["role"], "tool");
        assert_eq!(
            wire["messages"][2]["tool_call_id"],
            wire["messages"][1]["tool_calls"][0]["id"]
        );
    }
    legacy["model"] = json!(DS_LEGACY);
    legacy["stream"] = json!(false);
    let res = send(&client, &https, CHAT, "chat", &legacy).await;
    assert_eq!(res.status(), 200);
    assert_eq!(
        res.json::<Value>().await.unwrap()["choices"][0]["finish_reason"],
        "tool_calls"
    );
    let (uri, _, wire) = calls.lock().unwrap().last().unwrap().clone();
    assert_eq!(uri.to_string(), CHAT);
    assert_eq!(wire["functions"], legacy["functions"]);
    assert_eq!(wire["function_call"], legacy["function_call"]);

    let tools = json!([{"type":"function","name":"lookup","parameters":{"type":"object"}}]);
    for (limit, choice, streamed) in [
        (1, "none", false),
        (4, "none", true),
        (1, "required", false),
    ] {
        let request = json!({"model":DS,"input":"fixture","store":false,"stream":streamed,
            "temperature":0.7,"top_p":0.9,"reasoning":{"effort":"medium"},
            "max_tool_calls":limit,"tool_choice":choice,"tools":tools});
        let res = send(&client, &https, RESPONSES, "responses", &request).await;
        let status = res.status();
        let text = res.text().await.unwrap();
        assert_eq!(status, 200, "{text}");
        let projected = if streamed {
            let events = sse_values(&text);
            assert_eq!(events.len(), 2, "{text}");
            assert_eq!(events[0]["type"], "response.created");
            assert_eq!(events[0]["response"]["reasoning"]["effort"], "medium");
            assert_eq!(events[1]["type"], "response.completed");
            events[1]["response"].clone()
        } else {
            serde_json::from_str(&text).unwrap()
        };
        assert_eq!(projected["temperature"], 0.7);
        assert_eq!(projected["top_p"], 0.9);
        assert_eq!(
            projected["reasoning"],
            json!({"effort":"medium","summary":"auto"})
        );
        assert_eq!(projected["usage"]["total_tokens"], 6);
        if choice == "required" {
            assert_eq!(projected["output"][0]["type"], "function_call");
            assert_eq!(projected["output"][0]["name"], "lookup");
        }
        let wire = calls.lock().unwrap().last().unwrap().2.clone();
        assert_eq!(wire["temperature"], 1.0);
        assert_eq!(wire["top_p"], 0.95);
        assert_eq!(wire["reasoning"]["effort"], "high");
        assert!(wire.get("max_tool_calls").is_none());
        assert_eq!(wire["tool_choice"], choice);
        assert_eq!(wire["tools"], tools);
    }
    backend.abort();
}

fn sse_values(sse: &str) -> Vec<Value> {
    sse.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|line| *line != "[DONE]")
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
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
            assert_eq!(second.status(), 503);
            assert_eq!(second.headers()["retry-after"], "1");
            assert_eq!(
                second.json::<Value>().await.unwrap()["error"]["type"],
                "api_error"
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

#[tokio::test]
async fn public_forwarding_hot_swaps_only_its_origin_and_keeps_its_model_grant() {
    async fn origin() -> (String, Calls, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let calls = Calls::default();
        let mock = Router::new().fallback(axum::routing::post(ds41_upstream)).with_state(calls.clone());
        (addr, calls, tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() }))
    }
    let (a, a_calls, a_task) = origin().await;
    let (b, b_calls, b_task) = origin().await;
    let dir = tempfile::tempdir().unwrap();
    let client = tls_client(dir.path());
    let publish = |url: &str, target: &str| {
        let value = json!({"model_forwarding":{"model-test-1":{"upstream_model":target,"origin":url}}});
        let file=dir.path().join("forwarding.next");fs::write(&file,value.to_string()).unwrap();fs::rename(file,dir.path().join("forwarding.json")).unwrap();
    };
    publish(&a, DS);
    let (mut gateway, _, tls, _) = start_fixture(dir.path(), &a, &client, None, true, false).await;
    let req = |model:&str| json!({"model":model,"messages":[{"role":"user","content":"ok"}]});
    assert_eq!(send(&client,&tls,CHAT,"forward-only",&req(DS)).await.status(),404);
    assert_eq!(send(&client,&tls,CHAT,"chat-no-model",&req("model-test-1")).await.status(),404);
    assert!(a_calls.lock().unwrap().is_empty());
    assert_eq!(send(&client,&tls,CHAT,"forward-only",&req("MODEL-TEST-1")).await.status(),200);
    assert_eq!(a_calls.lock().unwrap().last().unwrap().2["model"],DS);
    publish(&b,DS);
    for _ in 0..45 {
        assert_eq!(send(&client,&tls,CHAT,"forward-only",&req("model-test-1")).await.status(),200);
        if !b_calls.lock().unwrap().is_empty() {break} tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(b_calls.lock().unwrap().last().unwrap().2["model"],DS);
    let count = b_calls.lock().unwrap().len();
    assert_eq!(send(&client,&tls,CHAT,"chat",&req(DS)).await.status(),200);
    assert_eq!(b_calls.lock().unwrap().len(),count);
    publish(&a,"unknown");
    tokio::time::sleep(Duration::from_millis(2400)).await;
    assert_eq!(send(&client,&tls,CHAT,"forward-only",&req("model-test-1")).await.status(),200);
    assert_eq!(b_calls.lock().unwrap().len(),count+1);
    assert!(gateway.0.try_wait().unwrap().is_none());
    a_task.abort(); b_task.abort();
}

#[tokio::test]
async fn reasoning_keyring_rotation_survives_bad_updates_and_keeps_metrics() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
    let dir = tempfile::tempdir().unwrap();
    let client = tls_client(dir.path());
    let replace = |config: Value| {
        let next = dir.path().join("next.json");
        fs::write(&next, config.to_string()).unwrap();
        fs::rename(next, dir.path().join("ring.json")).unwrap();
    };
    let mut ring = json!({"active":"first", "keys":{"first":B64.encode([1;32])},
        "callers":["ingress-caller:responses"]});
    replace(ring.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mock = Router::new().route(RESPONSES, axum::routing::post(|Json(body): Json<Value>| async move {
        assert_eq!(body["store"], false);
        if body["input"].is_array() {
            assert_eq!(body["input"][0]["content"][0]["text"], "fixture");
        }
        Json(json!({"id":"resp_test","object":"response","status":"completed",
            "output":[{"type":"reasoning","id":"rs_test","summary":[],
                "content":[{"type":"reasoning_text","text":"fixture"}]}],
            "usage":{"input_tokens":10,"output_tokens":1,"total_tokens":11,
                "input_tokens_details":{"cached_tokens":0}}}))
    }));
    let backend = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let (_gw, _, tls, mgmt) = start_fixture(dir.path(), &url, &client, None, true, false).await;
    let issue = json!({"model":DS,"input":"test","include":["reasoning.encrypted_content"]});
    let token = || async {
        let r = send(&client, &tls, RESPONSES, "responses", &issue).await;
        let body: Value = r.error_for_status().unwrap().json().await.unwrap();
        body["output"][0]["encrypted_content"].as_str().unwrap().to_owned()
    };
    let metrics = || async {
        client.get(format!("{mgmt}/metrics")).send().await.unwrap().text().await.unwrap()
    };
    let old = token().await;
    assert!(old.starts_with("shim-r1.first."));
    ring["active"] = json!("next");
    replace(ring.clone()); // Missing active key. The last good snapshot must survive.
    tokio::time::timeout(Duration::from_secs(8), async {
        while !metrics().await.contains(r#"operation="reload",result="error"} 1"#) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    assert!(token().await.starts_with("shim-r1.first."));
    ring["keys"]["next"] = json!(B64.encode([2;32]));
    replace(ring);
    tokio::time::timeout(Duration::from_secs(8), async {
        while !metrics().await.contains(r#"operation="reload",result="success"} 1"#) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    assert!(token().await.starts_with("shim-r1.next."));
    let mut resume = json!({"model":DS,"input":[
        {"type":"reasoning","id":"rs_test","encrypted_content":old,"summary":[]},
        {"role":"user","content":"continue"}]});
    assert_eq!(send(&client, &tls, RESPONSES, "responses", &resume).await.status(), 200);
    resume["input"][0]["id"] = json!("rs_other");
    assert_eq!(send(&client, &tls, RESPONSES, "responses", &resume).await.status(), 400);
    let text = metrics().await;
    assert!(text.contains(r#"operation="encrypt",result="success"} 3"#));
    assert!(text.contains(r#"operation="decrypt",result="success"} 1"#));
    assert!(text.contains(r#"operation="decrypt",result="authentication"} 1"#));
    assert!(!text.contains(&old));
    backend.abort();
}
