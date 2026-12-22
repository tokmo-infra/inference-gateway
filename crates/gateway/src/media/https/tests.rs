use std::sync::atomic::Ordering;

use super::*;
use crate::{
    config::Rules,
    media::{Adapter, DEEPSEEK_IMAGE_RESULT},
    protocol::{Api, stream::encode_event},
    transport::{
        self, App,
        budget::Budget,
        listener::{LimitedListener, Peer},
    },
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Request, State},
    response::Response,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::sync::Mutex;
use tokio::{
    net::{TcpListener, UnixListener},
    task::JoinHandle,
};

const MODEL: &str = "deepseek-v4.1-flash-1017";
const HOST: &str = "images.example.test";
const CDN: &str = "cdn.example.test";
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+j0ioAAAAASUVORK5CYII=";
const TEXT: &str = "fixture answer";

struct Task(JoinHandle<()>);
impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) struct Origin {
    port: u16,
    cert: reqwest::Certificate,
    pub(super) deadline: Duration,
    pub(super) max_bytes: usize,
}
impl Origin {
    pub(super) fn connect(
        &self,
        client: reqwest::ClientBuilder,
        host: &str,
        path: &str,
    ) -> Result<reqwest::ClientBuilder> {
        // This is compiled only into tests. Pin two synthetic DNS names to the
        // local TLS listener; an unexpected destination never does a lookup.
        if !matches!(host, HOST | CDN) {
            return Err(blocked(path));
        }
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        Ok(client
            .add_root_certificate(self.cert.clone())
            .dns_resolver(Arc::new(PinnedDns(host.into(), vec![addr]))))
    }
}

fn reply(status: u16, headers: &[(&str, &str)], body: Body) -> Response {
    let mut result = Response::builder().status(status);
    for (name, value) in headers {
        result = result.header(*name, *value);
    }
    result.body(body).unwrap()
}

static SECOND_URL: tokio::sync::Notify = tokio::sync::Notify::const_new();
static FLAKY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static FAILURES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static MISSING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

async fn origin(req: Request) -> Response {
    assert!(
        ![
            "authorization",
            "proxy-authorization",
            "cookie",
            "referer",
            "x-tenant-id",
            "x-session-id"
        ]
        .iter()
        .any(|h| req.headers().contains_key(*h))
    );
    assert_eq!(req.headers()[header::ACCEPT_ENCODING], "identity");
    let redirect = |location: &str| reply(302, &[("location", location)], Body::empty());
    let png = || Body::from(STANDARD.decode(PNG).unwrap());
    match req.uri().path() {
        "/second" => {
            SECOND_URL.notify_one();
            reply(200, &[("content-type", "image/png")], png())
        }
        "/flaky" if FLAKY.fetch_add(1, Ordering::Relaxed) < 2 => reply(502, &[], Body::empty()),
        "/flaky" => reply(200, &[("content-type", "image/png")], png()),
        "/persistent" => {
            FAILURES.fetch_add(1, Ordering::Relaxed);
            reply(503, &[], Body::empty())
        }
        "/missing" => {
            MISSING.fetch_add(1, Ordering::Relaxed);
            reply(404, &[], Body::empty())
        }
        "/test-image" => reply(200, &[("content-type", "image/png")],
            Body::from(std::fs::read(std::env::var("SHIM_TEST_PNG").unwrap()).unwrap())),
        "/test-video" => reply(200, &[("content-type", "video/mp4")],
            Body::from(std::fs::read(std::env::var("SHIM_TEST_MP4").unwrap()).unwrap())),
        "/png" => reply(200, &[("content-type", "image/x-png; marker=1")], png()),
        "/opaque-png" => reply(200, &[("content-type", "application/octet-stream")], png()),
        "/opaque-html" => reply(200, &[("content-type", "application/octet-stream")], Body::from("<html>")),
        "/cdn-webp-label" => reply(200, &[("content-type", "image/webp")], png()),
        "/needs-query" if req.uri().query() == Some("signed=fixture%2Btoken") => {
            reply(200, &[("content-type", "image/png")], png())
        }
        "/redirect" => redirect("https://cdn.example.test/relative"),
        "/relative" => redirect("png"),
        "/loop" => redirect("/loop"),
        "/downgrade" => redirect("http://images.example.test/png"),
        "/private" => redirect("https://127.0.0.1/"),

        "/userinfo" => redirect("https://user@images.example.test/png"),
        "/missing-location" => reply(302, &[], Body::empty()),
        "/expired" => redirect("/404?signed=never-echo"),
        "/private-file" => reply(403, &[], Body::from("private-body")),
        "/too-big" => reply(413, &[], Body::empty()),
        "/busy" => reply(429, &[], Body::empty()),
        "/unavailable" => reply(503, &[], Body::empty()),
        "/text" => reply(
            200,
            &[("content-type", "text/html")],
            Body::from("text fixture"),
        ),
        "/bad-image" => reply(
            200,
            &[("content-type", "image/png")],
            Body::from("not a PNG"),
        ),
        "/empty" => reply(200, &[("content-type", "image/png")], Body::empty()),
        "/encoded" => reply(
            200,
            &[("content-type", "image/png"), ("content-encoding", "gzip")],
            png(),
        ),
        "/large" => reply(
            200,
            &[("content-type", "image/png")],
            Body::from(vec![0; 513]),
        ),
        "/paced" => reply(
            200,
            &[("content-type", "image/png")],
            Body::from(vec![0; 32 * 1024]),
        ),
        "/chunked" => reply(
            200,
            &[("content-type", "image/png")],
            Body::from_stream(futures_util::stream::iter(
                [Bytes::from(vec![0; 256]), Bytes::from(vec![0; 257])].map(Ok::<_, std::io::Error>),
            )),
        ),
        "/slow" => reply(
            200,
            &[("content-type", "image/png")],
            Body::from_stream(async_stream::stream! {
                yield Ok::<_, std::io::Error>(Bytes::from_static(b"partial"));
                tokio::time::sleep(Duration::from_secs(3)).await;
            }),
        ),
        _ => reply(404, &[], Body::empty()),
    }
}

#[allow(deprecated)] // Same ring provider as the gateway executable.
async fn fixture_origin(deadline: Duration, max_bytes: usize) -> (Origin, Task) {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec![HOST.into(), CDN.into()]).unwrap();
    let der = cert.der().to_vec();
    let tls = axum_server::tls_rustls::RustlsConfig::from_der(
        vec![der.clone()],
        key_pair.serialize_der(),
    )
    .await
    .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let router = Router::new().fallback(origin);
    let server = axum_server::from_tcp_rustls(listener, tls).serve(router.into_make_service());
    let task = Task(tokio::spawn(async { server.await.unwrap() }));
    (
        Origin {
            port,
            cert: reqwest::Certificate::from_der(&der).unwrap(),
            deadline,
            max_bytes,
        },
        task,
    )
}

#[test]
fn validates_url_targets_and_the_entire_dns_answer_before_connecting() {
    for url in [
        "http://images.example.test/png",
        "https:images.example.test/png",
        "//images.example.test/png",
        "https:///images.example.test/png",
        "https://images.example.test:8443/png",
        "https://images.example.test/#fragment",
        "https://@images.example.test/png",
        "https://user:pw@images.example.test/png",
        "https://images.example.test\\more",
        "https://localhost/png",
        "https://service.internal/png",
        "https://127.0.0.1/png",
        "https://2130706433/png",
        "https://[::ffff:127.0.0.1]/png",
        "https://8.8.8.8/png",
        "https://images.example.test./png",
    ] {
        assert_eq!(
            target(url, None, "fixture.url")
                .unwrap_err()
                .param
                .as_deref(),
            Some("fixture.url"),
            "{url}"
        );
    }
    assert!(target("HTTPS://images.example.test:443/png", None, "fixture").is_ok());
    let allowed: SocketAddr = "8.8.8.8:443".parse().unwrap();
    assert!(
        validate_addresses(
            &[allowed, "[2606:4700::1111]:443".parse().unwrap()],
            "fixture"
        )
        .is_ok()
    );
    for addr in [
        "0.0.0.0",
        "10.0.0.1",
        "100.64.0.1",
        "127.0.0.1",
        "169.254.169.254",
        "172.16.0.1",
        "192.168.0.1",
        "198.18.0.1",
        "203.0.113.1",
        "224.0.0.1",
        "::1",
        "::ffff:8.8.8.8",
        "64:ff9b::a00:1",
        "fe80::1",
        "fd00::1",
        "2001:db8::1",
        "2001::1",
        "2002:7f00:1::",
        "3fff::1",
        "ff02::1",
    ] {
        let addr = SocketAddr::new(addr.parse().unwrap(), 443);
        assert_eq!(
            validate_addresses(&[allowed, addr], "fixture")
                .unwrap_err()
                .code,
            "media_url_not_supported",
            "{addr}"
        );
    }
}

#[tokio::test]
async fn image_recovers_from_stalled_tls_without_downgrading_or_leaking_slots() {
    let (mut fixture, _server) = fixture_origin(Duration::from_secs(7), 512).await;
    let target_port = fixture.port;
    let front = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    fixture.port = front.local_addr().unwrap().port();
    let proxy = tokio::spawn(async move {
        let (_stalled, _) = front.accept().await.unwrap();
        let (mut live, _) = front.accept().await.unwrap();
        let mut origin = tokio::net::TcpStream::connect(("127.0.0.1", target_port)).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut live, &mut origin).await;
    });
    let fetcher = Fetcher { fixture: Some(fixture), ..Fetcher::new() };
    let url = target(&format!("https://{HOST}/png"), None, "image_url").unwrap();
    let (_, bytes) = fetcher.fetch(url, "image_url").await.unwrap();
    assert_eq!(STANDARD.encode(bytes), PNG);
    assert_eq!(fetcher.downloads.available_permits(), PARALLEL_DOWNLOADS);
    proxy.abort();
}

#[tokio::test]
async fn queued_download_retries_only_transient_errors_and_releases_slots() {
    let (fixture, _server) = fixture_origin(Duration::from_secs(2), 512).await;
    let fetcher = Fetcher { fixture: Some(fixture), ..Fetcher::new() };
    let url = |route| target(&format!("https://{HOST}/{route}"), None, "fixture").unwrap();
    let slots = fetcher.downloads.acquire_many(PARALLEL_DOWNLOADS as u32).await.unwrap();
    let work = fetcher.fetch(url("flaky"), "fixture");
    tokio::pin!(work);
    assert!(tokio::time::timeout(Duration::from_millis(30), &mut work).await.is_err());
    assert_eq!(FLAKY.load(Ordering::Relaxed), 0);
    drop(slots);
    assert_eq!(STANDARD.encode(work.await.unwrap().1), PNG);
    assert_eq!(FLAKY.load(Ordering::Relaxed), 3);
    assert_eq!(fetcher.fetch(url("persistent"), "fixture").await.unwrap_err().status, 502);
    assert_eq!(FAILURES.load(Ordering::Relaxed), 3);
    assert_eq!(fetcher.fetch(url("missing"), "fixture").await.unwrap_err().status, 400);
    assert_eq!(MISSING.load(Ordering::Relaxed), 1);
    assert_eq!(fetcher.downloads.available_permits(), PARALLEL_DOWNLOADS);
    let ips = vec![SocketAddr::from(([1,1,1,1],443)), SocketAddr::from(([8,8,8,8],443))];
    let retry = Retry { attempt: 1, ..Retry::default() };
    assert_eq!(retry.rotate(ips.clone()), vec![ips[1], ips[0]]);
}

#[tokio::test]
async fn tls_download_validates_every_redirect_and_rejects_unbounded_or_non_image_responses() {
    let (fixture, _server) = fixture_origin(Duration::from_millis(700), 512).await;
    let fetcher = Fetcher {
        fixture: Some(fixture),
        ..Fetcher::new()
    };
    for route in ["png", "opaque-png", "cdn-webp-label", "redirect", "needs-query?signed=fixture%2Btoken"] {
        let url = target(&format!("https://{HOST}/{route}"), None, "fixture").unwrap();
        let (mime, data) = fetcher.fetch(url, "fixture").await.unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(STANDARD.encode(data), PNG);
    }
    for (route, code, status) in [
        ("loop", "media_url_redirect_limit", 400),
        ("private", "media_url_not_supported", 400),
        ("bad-image", "invalid_media", 400),
        ("opaque-html", "invalid_media", 400),
        ("downgrade", "media_url_not_supported", 400),
        ("userinfo", "media_url_not_supported", 400),
        ("missing-location", "media_url_fetch_failed", 502),
        ("404", "media_url_fetch_failed", 400),
        ("expired", "media_url_fetch_failed", 400),
        ("private-file", "media_url_fetch_failed", 400),
        ("too-big", "media_too_large", 413),
        ("busy", "media_url_fetch_failed", 502),
        ("unavailable", "media_url_fetch_failed", 502),
        ("text", "unsupported_media_type", 415),
        ("encoded", "unsupported_media_encoding", 415),
        ("large", "media_too_large", 413),
        ("chunked", "media_too_large", 413),
        ("empty", "invalid_media", 400),
        ("slow", "media_url_timeout", 504),
    ] {
        let url = target(
            &format!("https://{HOST}/{route}?signed=never-echo"),
            None,
            "fixture.url",
        )
        .unwrap();
        let err = fetcher.fetch(url, "fixture.url").await.unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.status, err.param.as_deref()),
            (code, status, Some("fixture.url")),
            "{route}"
        );
        assert!(!err.message.contains("never-echo"));
        assert!(!err.message.contains("private-body"));
        if matches!(route, "404" | "expired") {
            assert!(err.message.contains("HTTP 404"));
        }
    }
}

#[tokio::test]
async fn https_download_charges_chunks_to_the_shared_bucket_under_its_deadline() {
    let (fixture, _server) = fixture_origin(Duration::from_secs(2), 64 * 1024).await;
    let bandwidth = Bandwidth::new(8000);
    let fetcher = Fetcher {
        fixture: Some(fixture),
        bandwidth: Some(bandwidth.clone()),
        ..Fetcher::new()
    };
    let url = |route| target(&format!("https://{HOST}/{route}"), None, "fixture").unwrap();
    let (_, png) = fetcher.fetch(url("png"), "fixture").await.unwrap();
    assert_eq!(
        bandwidth.charged_bytes.load(Ordering::Relaxed),
        png.len() as u64
    );

    // A partial response still consumes budget while the origin stalls.
    let err = fetcher.fetch(url("slow"), "fixture").await.unwrap_err();
    assert_eq!(err.code, "media_url_timeout");
    assert!(err.message.contains("reading the image response body"));
    let charged = png.len() + b"partial".len();
    assert_eq!(
        bandwidth.charged_bytes.load(Ordering::Relaxed),
        charged as u64
    );

    // Another user of the same bucket has spent its burst. The origin can
    // serve this response immediately, but the download cannot consume it.
    bandwidth.take(256 * 1024 - charged).await;
    let err = fetcher.fetch(url("paced"), "fixture").await.unwrap_err();
    assert_eq!((err.status, err.code.as_str()), (504, "media_url_timeout"));
    assert!(err.message.contains("waiting for gateway media bandwidth"));
}

async fn worker_result(axum::extract::Path(mode): axum::extract::Path<String>) -> Response {
    let image = [("content-type", "image/png")];
    match mode.as_str() {
        "declared-large" => reply(
            200,
            &[
                image[0],
                ("content-length", &(DEEPSEEK_IMAGE_RESULT + 1).to_string()),
            ],
            Body::from_stream(async_stream::stream! {
                yield Ok::<_, std::io::Error>(Bytes::from_static(b"x"));
                std::future::pending::<()>().await;
            }),
        ),
        "exact" | "streamed-large" => reply(
            200,
            &image,
            Body::from_stream(async_stream::stream! {
                let chunk = Bytes::from(vec![0; 64 * 1024]);
                for _ in 0..DEEPSEEK_IMAGE_RESULT / chunk.len() {
                    yield Ok::<_, std::io::Error>(chunk.clone());
                }
                if mode == "streamed-large" {
                    yield Ok(Bytes::from_static(b"x"));
                }
            }),
        ),
        "unchanged" => reply(204, &[("x-media-type", "image/png")], Body::empty()),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn deepseek_worker_result_limit_covers_declared_streamed_and_unchanged_bytes() {
    let scratch = tempfile::tempdir_in("/tmp").unwrap();
    let socket = scratch.path().join("media.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let worker = Router::new().route("/result/{mode}", get(worker_result));
    let _worker = Task(tokio::spawn(async move {
        axum::serve(listener, worker).await.unwrap()
    }));
    let adapter = Adapter::new(true, false, socket.to_str().unwrap(), true).unwrap();
    let client = reqwest::Client::builder()
        .unix_socket(socket.to_str().unwrap())
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let result = |mode| client.get(format!("http://media/result/{mode}")).send();
    let path = "messages[0].content[0].image_url.url";
    let invalid = |err: crate::error::ApiError| {
        assert_eq!(
            (err.status, err.code.as_str(), err.param.as_deref()),
            (502, "media_worker_invalid_result", Some(path))
        );
    };
    let exact = result("exact").await.unwrap();
    assert_eq!(exact.content_length(), None);
    let (_, payload, changed, _) = adapter
        .read_result(exact, PNG, 0, path, true, "image", "deepseek", None, None)
        .await
        .unwrap();
    assert!(changed);
    assert_eq!(
        STANDARD.decode(payload).unwrap().len(),
        DEEPSEEK_IMAGE_RESULT
    );

    for (mode, size) in [
        ("declared-large", Some((DEEPSEEK_IMAGE_RESULT + 1) as u64)),
        ("streamed-large", None),
    ] {
        let res = result(mode).await.unwrap();
        assert_eq!(res.content_length(), size);
        invalid(
            adapter
                .read_result(res, PNG, 0, path, true, "image", "deepseek", None, None)
                .await
                .err()
                .unwrap(),
        );
    }

    // Both sizes occupy the same base64 length. Padding decides the boundary.
    let prefix = "data:image/png;base64,";
    for size in [DEEPSEEK_IMAGE_RESULT, DEEPSEEK_IMAGE_RESULT + 1] {
        let mut input = prefix.to_owned();
        STANDARD.encode_string(vec![0; size], &mut input);
        let res = result("unchanged").await.unwrap();
        let actual = adapter
            .read_result(
                res,
                &input,
                prefix.len(),
                path,
                false,
                "image",
                "deepseek",
                None,
                None,
            )
            .await;
        if size == DEEPSEEK_IMAGE_RESULT {
            let (_, output, changed, _) = actual.unwrap();
            assert!(!changed);
            assert!(output == input);
        } else {
            invalid(actual.err().unwrap());
        }
    }

    let budget = crate::transport::budget::Budget::new(512);
    let denied = adapter
        .read_result(
            result("exact").await.unwrap(),
            PNG,
            0,
            path,
            true,
            "image",
            "kimi-live-v1",
            None,
            Some(budget.reservation()),
        )
        .await;
    assert_eq!(denied.err().unwrap().code, "gateway_capacity_exceeded");
    assert_eq!(budget.used(), 0);
    let (_, payload, _, _) = adapter
        .read_result(
            result("streamed-large").await.unwrap(),
            PNG,
            0,
            path,
            true,
            "image",
            "kimi-live-v1",
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        STANDARD.decode(payload).unwrap().len(),
        DEEPSEEK_IMAGE_RESULT + 1
    );
}

// The CPU worker fixture checks the exact bytes and profile on the real Unix
// socket client, including native (204) results that reuse the input bytes.
async fn worker_submit(req: Request) -> Response {
    assert!(matches!(
        req.headers()["x-media-profile"].to_str().unwrap(),
        "deepseek" | crate::media::REMOTE_IMAGE_PROFILE | crate::media::REMOTE_GLM | crate::media::REMOTE_KIMI
    ));
    assert_eq!(req.headers()["x-media-scope"].len(), 64);
    assert_eq!(req.headers()[header::CONTENT_TYPE], "image/png");
    let body = axum::body::to_bytes(req.into_body(), 512).await.unwrap();
    if body != STANDARD.decode(PNG).unwrap() {
        return reply(400, &[], Body::from(r#"{"error":"invalid_media"}"#));
    }
    reply(202, &[], Body::from(r#"{"id":"fixture"}"#))
}

async fn remote_worker_health() -> Response {
    reply(
        200,
        &[(crate::media::REMOTE_IMAGE_CAPABILITY, "1")],
        Body::empty(),
    )
}

#[test]
fn passive_history_counts_only_inline_screenshots() {
    use crate::media::has_large_inline_image;
    let data_url = format!("data:image/png;base64,{PNG}");
    let body = |output_type, url: &str| {
        json!({"input":[{"type":"computer_call_output",
        "output":{"type":output_type,"image_url":url}}]})
    };
    let screenshot = |url: &str| body("computer_screenshot", url);
    assert!(has_large_inline_image(&screenshot(&data_url), Api::Responses, true));
    assert!(!has_large_inline_image(&screenshot(&data_url), Api::Responses, false));
    assert!(!has_large_inline_image(&body("text", &data_url), Api::Responses, true));
    for url in [
        "",
        "https://example.test/image.png",
        "data:image/png;base64,",
        "data:text/plain;base64,YQ==",
        "data:image/png,YQ==",
        "data:image/png;base64,!!==",
        "data:image/png;base64,YQ==YQ==",
        "data:image/png;base64,Yh==",
    ] {
        assert!(
            !has_large_inline_image(&screenshot(url), Api::Responses, true),
            "{url}"
        );
    }
}

fn upstream_body(api: Api) -> Value {
    match api {
        Api::Chat => json!({"id":"chat-test","object":"chat.completion","choices":[
            {"index":0,"message":{"role":"assistant","content":TEXT},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12,"prompt_tokens_details":{"cached_tokens":0}}}),
        Api::Responses => {
            json!({"id":"resp-test","object":"response","status":"completed","created_at":1,
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":TEXT}]}],
            "usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12,"input_tokens_details":{"cached_tokens":0}}})
        }
        Api::Messages => {
            json!({"id":"msg-test","type":"message","role":"assistant","stop_reason":"end_turn",
            "content":[{"type":"text","text":TEXT}],"usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":0}})
        }
        _ => unreachable!(),
    }
}

fn upstream_events(api: Api, done: Value) -> Vec<u8> {
    let mut frames = Vec::new();
    let mut add = |event, value| frames.extend(encode_event(event, &value));
    match api {
        Api::Chat => {
            add(
                "",
                json!({"choices":[{"index":0,"delta":{"content":TEXT}}]}),
            );
            add(
                "",
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":done["usage"]}),
            );
            add("", json!("[DONE]"));
        }
        Api::Responses => {
            add(
                "response.output_text.delta",
                json!({"type":"response.output_text.delta","delta":TEXT}),
            );
            add(
                "response.completed",
                json!({"type":"response.completed","response":done}),
            );
        }
        Api::Messages => {
            add(
                "message_start",
                json!({"type":"message_start","message":done}),
            );
            add(
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":TEXT}}),
            );
            add(
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            );
            add("message_stop", json!({"type":"message_stop"}));
        }
        _ => unreachable!(),
    }
    frames
}

type Seen = Arc<Mutex<Vec<Value>>>;

async fn upstream(State(seen): State<Seen>, req: Request) -> Response {
    let api = Api::from_endpoint(req.uri().path()).unwrap();
    let body: Value =
        serde_json::from_slice(&axum::body::to_bytes(req.into_body(), 8192).await.unwrap())
            .unwrap();
    let stream = body["stream"] == true;
    seen.lock().unwrap().push(body);
    let result = upstream_body(api);
    if stream {
        reply(
            200,
            &[("content-type", "text/event-stream")],
            Body::from(upstream_events(api, result)),
        )
    } else {
        use axum::response::IntoResponse;
        Json(result).into_response()
    }
}

fn payload(api: Api, image: Option<&str>, stream: bool) -> Value {
    let data = format!("data:image/png;base64,{PNG}");
    let url = image.unwrap_or(&data);
    let part = match api {
        Api::Chat => json!({"type":"image_url","image_url":{"url":url,"detail":"high"}}),
        Api::Responses => json!({"type":"input_image","image_url":url,"detail":"high"}),
        Api::Messages => json!({"type":"image","source":if image.is_some() {
            json!({"type":"url","url":url})
        } else { json!({"type":"base64","media_type":"image/png","data":PNG}) }}),
        _ => unreachable!(),
    };
    let input = if api == Api::Responses {
        "input"
    } else {
        "messages"
    };
    let mut body = json!({"model":"deepseek-4.1-flash","stream":stream,
        input:[{"role":"user","content":[part]}]});
    if api == Api::Responses {
        body["store"] = json!(false);
    }
    body
}

#[tokio::test]
async fn worker_without_remote_opt_in_blocks_fetch() {
    let (origin, _origin) = fixture_origin(Duration::from_secs(3), MAX_BYTES).await;
    let scratch = tempfile::tempdir_in("/tmp").unwrap();
    let socket = scratch.path().join("media.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    // An older worker does not send the capability header at all.
    let worker = Router::new().route("/image/health", get(|| async { Json(json!({})) }));
    let _worker = Task(tokio::spawn(async move {
        axum::serve(listener, worker).await.unwrap()
    }));
    let bandwidth = Bandwidth::new(1_000_000_000);
    let mut adapter = Adapter::new(true, false, socket.to_str().unwrap(), true)
        .unwrap()
        .with_bandwidth(Some(bandwidth.clone()));
    adapter.https.as_mut().unwrap().fixture = Some(origin);
    let mut body = payload(Api::Chat, Some(&format!("https://{HOST}/png")), false);
    let original = body.clone();
    let budget = Budget::new(128 * 1024 * 1024);
    let err = adapter
        .transform(
            &mut body,
            Api::Chat,
            "worker",
            Some(&"a".repeat(64)),
            &mut budget.reservation(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.code.as_str()),
        (503, "media_url_requires_isolated_worker")
    );
    assert_eq!(bandwidth.charged_bytes.load(Ordering::Relaxed), 0);
    assert_eq!(body, original);
}

#[tokio::test]
async fn deepseek_inline_pair_uses_extra_scratch_or_falls_back_to_serial() {
    use crate::media::{DEEPSEEK_IMAGE_WIRE, DEEPSEEK_RESULT_SCRATCH};
    let scratch = tempfile::tempdir_in("/tmp").unwrap();
    let socket = scratch.path().join("media.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let started = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let worker = Router::new()
        .route("/image/v1/jobs", post(worker_submit))
        .route(
            "/image/v1/jobs/fixture",
            get({
                let (started, release) = (started.clone(), release.clone());
                move || {
                    let (started, release) = (started.clone(), release.clone());
                    async move {
                        started.add_permits(1);
                        release.acquire().await.unwrap().forget();
                        reply(204, &[("x-media-type", "image/png")], Body::empty())
                    }
                }
            }),
        );
    let _worker = Task(tokio::spawn(async move {
        axum::serve(listener, worker).await.unwrap()
    }));
    let mut adapter = Adapter::new(true, false, socket.to_str().unwrap(), false).unwrap();
    // Use the separate expanded lane pool so concurrent fixture tests don't steal this lane.
    adapter.expanded = true;
    adapter.image_backlog = 0;
    adapter.tokens = Arc::new(Semaphore::new(64));
    adapter.image_window = 2;
    let one_scratch = PNG.len() + DEEPSEEK_RESULT_SCRATCH;
    let output = 4 * DEEPSEEK_IMAGE_WIRE;
    let scope = "a".repeat(64);
    for (parallel, extra) in [(true, one_scratch), (false, one_scratch - 1)] {
        let mut body = payload(Api::Chat, None, false);
        let items = body["messages"][0]["content"].as_array_mut().unwrap();
        items.push(items[0].clone());
        let budget = Budget::new(output + one_scratch + extra);
        let mut reservation = budget.reservation();
        let (result, ()) = tokio::join!(
            adapter.transform(
                &mut body,
                Api::Chat,
                "worker",
                Some(&scope),
                &mut reservation
            ),
            async {
                let started = &started;
                let enter = |n| async move {
                    tokio::time::timeout(Duration::from_secs(3), started.acquire_many(n))
                        .await
                        .unwrap()
                        .unwrap()
                        .forget();
                };
                if parallel {
                    enter(2).await;
                    assert_eq!(budget.used(), output + 2 * one_scratch);
                    release.add_permits(2);
                } else {
                    for _ in 0..2 {
                        enter(1).await;
                        assert_eq!(budget.used(), output + one_scratch);
                        release.add_permits(1);
                    }
                }
            }
        );
        result.unwrap();
        assert_eq!(budget.used(), output);
    }
}

#[tokio::test]
async fn ds41_admits_all_image_outputs_before_fetch_or_worker() {
    let (origin, _origin) = fixture_origin(Duration::from_secs(3), MAX_BYTES).await;
    let scratch = tempfile::tempdir_in("/tmp").unwrap();
    let socket = scratch.path().join("media.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let submissions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let worker_submissions = submissions.clone();
    let worker = Router::new()
        .route("/image/health", get(remote_worker_health))
        .route(
            "/image/v1/jobs",
            post(move |req: Request| {
                let submissions = worker_submissions.clone();
                async move {
                    submissions.fetch_add(1, Ordering::Relaxed);
                    worker_submit(req).await
                }
            }),
        )
        .route(
            "/image/v1/jobs/fixture",
            get(|| async {
                reply(
                    200,
                    &[("content-type", "image/png"), ("x-media-changed", "1")],
                    Body::from(STANDARD.decode(PNG).unwrap()),
                )
            }),
        );
    let _worker = Task(tokio::spawn(async move {
        axum::serve(listener, worker).await.unwrap()
    }));
    let bandwidth = Bandwidth::new(1_000_000_000);
    let mut adapter = Adapter::new(true, false, socket.to_str().unwrap(), true)
        .unwrap()
        .with_bandwidth(Some(bandwidth.clone()));
    adapter.https.as_mut().unwrap().fixture = Some(origin);
    let scope = "a".repeat(64);
    // The old fixed URL charge (160 MiB) fit, even with these inline parts.
    let budget = Budget::new(164 * 1024 * 1024);
    let build = |urls: usize, inline: usize| {
        let mut body = payload(Api::Chat, None, false);
        let content = body["messages"][0]["content"].as_array_mut().unwrap();
        let inline_part = content.pop().unwrap();
        let url_part = json!({
            "type":"image_url",
            "image_url":{"url":format!("https://{HOST}/png"),"detail":"high"}
        });
        content.extend(std::iter::repeat_n(url_part, urls));
        content.extend(std::iter::repeat_n(inline_part, inline));
        body
    };
    for (urls, inline) in [(MAX_IMAGES, 4), (0, 16)] {
        let mut body = build(urls, inline);
        let original = body.clone();
        let ingress = serde_json::to_vec(&body).unwrap().len() * 8 + 65536;
        let mut reservation = budget.reservation();
        reservation.resize(ingress).unwrap();
        let err = adapter
            .transform(
                &mut body,
                Api::Chat,
                "worker",
                Some(&scope),
                &mut reservation,
            )
            .await
            .unwrap_err();
        assert_eq!(
            (err.status, err.code.as_str()),
            (503, "gateway_capacity_exceeded")
        );
        assert_eq!(body, original);
        assert_eq!(budget.used(), ingress);
        assert_eq!(submissions.load(Ordering::Relaxed), 0);
        assert_eq!(bandwidth.charged_bytes.load(Ordering::Relaxed), 0);
    }
    assert_eq!(budget.used(), 0);

    for (urls, inline) in [(1, 1), (0, MAX_IMAGES + 1)] {
        if urls == 0 {
            // Inline images still work without HTTPS or a URL count limit.
            adapter.https = None;
        }
        let before = submissions.load(Ordering::Relaxed);
        let mut body = build(urls, inline);
        let mut reservation = budget.reservation();
        reservation
            .resize(serde_json::to_vec(&body).unwrap().len() * 8 + 65536)
            .unwrap();
        adapter
            .transform(
                &mut body,
                Api::Chat,
                "worker",
                Some(&scope),
                &mut reservation,
            )
            .await
            .unwrap();
        assert_eq!(submissions.load(Ordering::Relaxed) - before, urls + inline);
        let wire = transport::budget::serialize_request(body, reservation).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&wire).unwrap(),
            build(0, urls + inline)
        );
        drop(wire);
        assert_eq!(budget.used(), 0);
    }
}

#[tokio::test]
async fn remote_pipeline_overlaps_one_get_and_releases_leases_on_cancel() {
    use crate::config::{MediaInputs, MediaLimits};
    let (origin, _origin) = fixture_origin(Duration::from_millis(800), MAX_BYTES).await;
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let path = temp.path().join("media.sock");
    let started = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let worker = Router::new()
        .route("/image/health", get(remote_worker_health))
        .route("/image/v1/jobs", post(worker_submit))
        .route("/image/v1/jobs/fixture", get({
            let (started, release) = (started.clone(), release.clone());
            move || {
                let (started, release) = (started.clone(), release.clone());
                async move {
                    started.add_permits(1);
                    release.acquire().await.unwrap().forget();
                    reply(200, &[("content-type", "image/png"), ("x-media-changed", "1")],
                        Body::from(STANDARD.decode(PNG).unwrap()))
                }
            }
        }));
    let listener = UnixListener::bind(&path).unwrap();
    let _worker = Task(tokio::spawn(async move { axum::serve(listener, worker).await.unwrap() }));
    let mut adapter = Adapter::new(true, false, path.to_str().unwrap(), true).unwrap();
    adapter.image_window = 4;
    adapter.https.as_mut().unwrap().fixture = Some(origin);
    let slots = adapter.tokens.available_permits();
    let budget = Budget::new(1024 << 20);
    let scope = "a".repeat(64);
    let policy = Some(MediaInputs {
        image_inline: true, image_url: true,
        limits: Some(MediaLimits {
            max_images: 600, max_videos: 1, image_mib: 128, video_mib: 150,
            total_mib: 150, body_mib: 256,
        }),
        ..Default::default()
    });
    let build = |second: &str| {
        let mut body = payload(Api::Chat, Some(&format!("https://{HOST}/png")), false);
        body["model"] = json!("deepseek-v4.1-flash-1214");
        let items = body["messages"][0]["content"].as_array_mut().unwrap();
        items.push(json!({"type":"image_url","image_url":{"url":format!("https://{HOST}/{second}")}}));
        body
    };
    let check_released = || {
        assert_eq!(budget.used(), 0);
        assert_eq!(adapter.tokens.available_permits(), slots);
        assert_eq!(adapter.https.as_ref().unwrap().downloads.available_permits(), PARALLEL_DOWNLOADS);
    };
    // The second GET must arrive while the first codec is blocked. Cancel
    // the client once both are in flight, without waiting for the codec.
    {
        let mut body = build("second");
        let mut lease = budget.reservation();
        let request = adapter.transform_with_policy(
            &mut body, Api::Chat, "worker", policy, Some(&scope), &mut lease);
        tokio::select! {
            result = request => panic!("early result {result:?}"),
            _ = async {
                started.acquire().await.unwrap().forget();
                SECOND_URL.notified().await;
            } => (),
            _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("no overlap"),
        }
    }
    check_released();
    release.add_permits(16);
    // When the first upload is invalid the second URL cannot change
    // either its public position or its status.
    let mut bad = build("text");
    bad["messages"][0]["content"][0]["image_url"]["url"] = json!(format!("https://{HOST}/bad-image"));
    let err = adapter.transform_with_policy(&mut bad, Api::Chat, "worker", policy,
        Some(&scope), &mut budget.reservation()).await.unwrap_err();
    assert_eq!(err.param.as_deref(), Some("messages[0].content[0].image_url.url"));
    check_released();
    for second in ["png", "text", "slow"] {
        let mut body = build(second);
        let result = adapter.transform_with_policy(&mut body, Api::Chat, "worker", policy,
            Some(&scope), &mut budget.reservation()).await;
        if second == "png" {
            result.unwrap();
            for item in body["messages"][0]["content"].as_array().unwrap() {
                assert_eq!(item["image_url"]["url"], format!("data:image/png;base64,{PNG}"));
            }
        } else {
            let err = result.unwrap_err();
            assert_eq!(err.param.as_deref(), Some("messages[0].content[1].image_url.url"));
        }
        check_released();
    }
}

#[tokio::test]
async fn remote_images_follow_the_inline_worker_capability() {
    let (origin, _origin) = fixture_origin(Duration::from_secs(3), MAX_BYTES).await;
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let path = temp.path().join("media.sock");
    let worker = Router::new()
        .route("/image/health", get(remote_worker_health))
        .route(
            "/image/v1/jobs",
            post(|req: Request| async {
                assert_eq!(
                    req.headers()["x-media-profile"],
                    crate::media::REMOTE_GLM
                );
                worker_submit(req).await
            }),
        )
        .route(
            "/image/v1/jobs/fixture",
            get(|| async {
                reply(
                    200,
                    &[("content-type", "image/png"), ("x-media-changed", "1")],
                    Body::from(STANDARD.decode(PNG).unwrap()),
                )
            }),
        );
    let listener = UnixListener::bind(&path).unwrap();
    let _worker = Task(tokio::spawn(async move {
        axum::serve(listener, worker).await.unwrap()
    }));
    let mut adapter = Adapter::new(true, false, path.to_str().unwrap(), true).unwrap();
    adapter.https.as_mut().unwrap().fixture = Some(origin);
    let budget = Budget::new(128 * 1024 * 1024);
    let scope = "a".repeat(64);
    let mut body = payload(Api::Chat, Some(&format!("https://{HOST}/png")), false);
    body["model"] = json!("unmanaged-text-fixture");
    let original = body.clone();
    let blocked = adapter
        .transform(
            &mut body,
            Api::Chat,
            "worker",
            Some(&scope),
            &mut budget.reservation(),
        )
        .await
        .unwrap_err();
    assert_eq!(blocked.code, "media_url_not_supported");
    assert_eq!(body, original);
    body["model"] = json!("glm-5.3-flash");
    let native_video = json!({"type":"video_url", "video_url":{"url":"native-opaque-video"}});
    body["messages"][0]["content"].as_array_mut().unwrap().push(native_video.clone());
    adapter
        .transform(
            &mut body,
            Api::Chat,
            "remote-images-worker",
            Some(&scope),
            &mut budget.reservation(),
        )
        .await
        .unwrap();
    assert_eq!(body["messages"][0]["content"].as_array().unwrap().last(), Some(&native_video));
    assert_eq!(
        body["messages"][0]["content"][0]["image_url"]["url"],
        format!("data:image/png;base64,{PNG}")
    );
    let mut nested = json!({"model":"unmanaged-text-fixture", "messages":[{"role":"user", "content":[{
        "type":"tool_result", "tool_use_id":"t1", "content":[{"type":"document", "source":{"type":"content", "content":[{
        "type":"image", "source":{"type":"url", "url":format!("https://{HOST}/png")}}]}}]}]}]});
    assert_eq!(
        adapter
            .transform(
                &mut nested,
                Api::Messages,
                "worker",
                Some(&scope),
                &mut budget.reservation()
            )
            .await
            .unwrap_err()
            .code,
        "media_url_not_supported"
    );
    nested["model"] = json!("glm-5.3-flash");
    adapter
        .transform(
            &mut nested,
            Api::Messages,
            "worker",
            Some(&scope),
            &mut budget.reservation(),
        )
        .await
        .unwrap();
    assert_eq!(
        nested
            .pointer("/messages/0/content/0/content/0/source/content/0/source/type")
            .unwrap(),
        "base64"
    );
    for root in ["input", "previous_input_messages"] {
        let mut history = json!({"model":"glm-5.3-flash", root:[{
            "type":"computer_call_output", "call_id":"c1", "output":{
                "type":"computer_screenshot", "image_url":format!("https://{HOST}/png")}},{
            "type":"custom_tool_call_output", "call_id":"c2", "output":[{
                "type":"input_image", "image_url":format!("https://{HOST}/png")}]}]});
        for i in 0..2 {
            let mut single = json!({"model":"unregistered-model", root:[history[root][i].clone()]});
            assert_eq!(
                adapter
                    .transform(
                        &mut single,
                        Api::Responses,
                        "worker",
                        Some(&scope),
                        &mut budget.reservation()
                    )
                    .await
                    .unwrap_err()
                    .code,
                "media_url_not_supported"
            );
        }
        adapter
            .transform(
                &mut history,
                Api::Responses,
                "worker",
                Some(&scope),
                &mut budget.reservation(),
            )
            .await
            .unwrap();
        assert_eq!(
            history[root][0]["output"]["image_url"],
            format!("data:image/png;base64,{PNG}")
        );
        assert_eq!(
            history[root][1]["output"][0]["image_url"],
            format!("data:image/png;base64,{PNG}")
        );
    }
}

fn image_gateway(rules: Rules, media: Adapter, bandwidth: &Arc<Bandwidth>) -> App {
    App {
        moonshot_messages_path: false,
        reasoning_keys: None,
        prompt_edge_identity: None,
        tls_callers: None,
        ledger: None,
        node: "test".into(),
        callers: None,
        failure_log: None,
        failure_log_unavailable: false,
        legacy_cache: None,
        rules: arc_swap::ArcSwap::from_pointee(rules),
        selected_origin_check: None,
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        media,
        history: None,
        history_models: Default::default(),
        tenant: "fixture".into(),
        key: vec![0; 32],
        body_budget: Budget::new(320 * 1024 * 1024),
        stream_budget: Budget::new(16 * 1024 * 1024),
        inflight: transport::Inflight::new(4),
        cpu: Arc::new(Semaphore::new(4)),
        metrics: Default::default(),
        workers: 1,
        rules_path: Default::default(),
        bandwidth: Some(bandwidth.clone()),
    }
}

#[tokio::test]
async fn image_capacity_failure_keeps_client_stream_mode_in_ledger() {
    use sha2::Digest;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let dir = tmp.path().join("ledger");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let cfg = tmp.path().join("callers.json");
    fs::write(
        &cfg,
        json!({"callers":{"fixture":{
            "key_sha256":[hex::encode(sha2::Sha256::digest(b"fixture-key"))],
            "src_cidrs":["127.0.0.1/32"],"models":[MODEL]
        }}})
        .to_string(),
    )
    .unwrap();
    let rules: Rules = serde_json::from_str(include_str!(
        "../../../../../configs/backend-bindings.loopback.json"
    ))
    .unwrap();
    rules.validate().unwrap();
    let media = Adapter::new(
        true,
        false,
        tmp.path().join("unused.sock").to_str().unwrap(),
        true,
    )
    .unwrap();
    let mut app = image_gateway(rules, media, &Bandwidth::new(1_000_000_000));
    // A single scratch reservation exceeds this pool. No worker or remote I/O is possible.
    app.body_budget = Budget::new(16 << 20);
    app.callers = Some(arc_swap::ArcSwap::from_pointee(
        transport::ingress::Registry::load(&cfg, None, false).unwrap(),
    ));
    let ledger = Arc::new(transport::ledger::Ledger::start(dir.clone()).unwrap());
    app.ledger = Some(ledger.clone());
    let shim = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = shim.local_addr().unwrap();
    let router = transport::router(Arc::new(app)).into_make_service_with_connect_info::<Peer>();
    let _gateway = Task(tokio::spawn(async move {
        axum::serve(LimitedListener::new(shim, 16), router)
            .await
            .unwrap()
    }));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let mut expected = std::collections::HashMap::new();
    for (stream, input) in [
        (Some(json!(true)), "true"),
        (Some(json!(false)), "false"),
        (None, "missing"),
        (Some(Value::Null), "null"),
    ] {
        let mut body = payload(Api::Chat, Some(&format!("https://{HOST}/png")), false);
        body["model"] = json!(MODEL);
        if let Some(value) = stream {
            body["stream"] = value;
        } else {
            body.as_object_mut().unwrap().remove("stream");
        }
        let response = client
            .post(format!("http://{addr}/v1/chat/completions"))
            .bearer_auth("fixture-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let id = response.headers()["x-tokmo-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        expected.insert(id, input);
        let result = response.json::<Value>().await.unwrap();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{result}");
        assert_eq!(result["error"]["code"], "gateway_capacity_exceeded");
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while !ledger
            .metrics()
            .contains("tokmo_shim_ledger_records_total 4\n")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(expected.len(), 4);
    for file in fs::read_dir(&dir).unwrap() {
        for line in fs::read_to_string(file.unwrap().path()).unwrap().lines() {
            let r: Value = serde_json::from_str(line).unwrap();
            assert_eq!(r["status"], 503);
            assert_eq!(r["err"], "gateway_capacity_exceeded");
            let input = expected.remove(r["rid"].as_str().unwrap()).unwrap();
            assert_eq!(r["stream_input"], input);
            assert_eq!(r["stream"], input == "true");
        }
    }
    assert!(expected.is_empty());
}

#[tokio::test]
async fn ds41_urls_and_inline_images_have_equal_wire_payloads_on_all_three_protocols() {
    let (origin, _origin) = fixture_origin(Duration::from_secs(3), MAX_BYTES).await;
    let scratch = tempfile::tempdir_in("/tmp").unwrap();
    let socket = scratch.path().join("media.sock");
    let worker = Router::new()
        .route("/image/health", get(remote_worker_health))
        .route("/image/v1/jobs", post(worker_submit))
        .route(
            "/image/v1/jobs/fixture",
            get(|| async {
                reply(
                    200,
                    &[("content-type", "image/png"), ("x-media-changed", "1")],
                    Body::from(STANDARD.decode(PNG).unwrap()),
                )
            }),
        );
    let _worker = Task(tokio::spawn(async move {
        axum::serve(UnixListener::bind(socket).unwrap(), worker)
            .await
            .unwrap()
    }));
    let seen = Seen::default();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend.local_addr().unwrap();
    let backend_router = Router::new().fallback(upstream).with_state(seen.clone());
    let _upstream = Task(tokio::spawn(async move {
        axum::serve(backend, backend_router).await.unwrap()
    }));
    let bandwidth = Bandwidth::new(1_000_000_000);
    let mut media = Adapter::new(
        true,
        false,
        scratch.path().join("media.sock").to_str().unwrap(),
        true,
    )
    .unwrap()
    .with_bandwidth(Some(bandwidth.clone()));
    media.https.as_mut().unwrap().fixture = Some(origin);
    let mut rules: Rules = serde_json::from_str(include_str!(
        "../../../../../configs/backend-bindings.loopback.json"
    ))
    .unwrap();
    rules
        .model_routes
        .insert(MODEL.into(), json!(format!("http://{backend_addr}")));
    rules.validate().unwrap();
    let app = image_gateway(rules, media, &bandwidth);
    let shim = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let shim_addr = shim.local_addr().unwrap();
    let router = transport::router(Arc::new(app)).into_make_service_with_connect_info::<Peer>();
    let _gateway = Task(tokio::spawn(async move {
        axum::serve(LimitedListener::new(shim, 16), router)
            .await
            .unwrap()
    }));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    for (api, include_image, stream) in [
        (Api::Chat, false),
        (Api::Messages, false),
        (Api::Responses, false),
        (Api::Responses, true),
    ]
    .into_iter()
    .flat_map(|(api, include)| [(api, include, false), (api, include, true)])
    {
        let endpoint = format!("http://{shim_addr}/v1/{}", api.endpoint());
        let request_body = |image: Option<&str>| {
            let mut body = payload(api, image, stream);
            if include_image {
                body["include"] = json!(["message.input_image.image_url"]);
            }
            body
        };
        let url = format!("https://{HOST}/redirect");
        for image in [None, Some(url.as_str())] {
            let resp = client
                .post(&endpoint)
                .json(&request_body(image))
                .header("authorization", "Bearer fixture-secret")
                .header("cookie", "fixture=secret")
                .send()
                .await
                .unwrap();
            let status = resp.status();
            let body = resp.text().await.unwrap();
            assert_eq!(status, StatusCode::OK, "{api:?} {stream}: {body}");
            assert!(body.contains(TEXT), "{body}");
            if stream {
                assert!(
                    body.contains(match api {
                        Api::Chat => "data: [DONE]",
                        Api::Responses => "event: response.completed",
                        _ => "event: message_stop",
                    }),
                    "{body}"
                );
            }
        }
        {
            let seen = seen.lock().unwrap();
            assert_eq!(
                seen[seen.len() - 2],
                seen[seen.len() - 1],
                "{api:?} {stream}"
            );
            assert!(!seen.last().unwrap().to_string().contains(HOST));
            if include_image {
                assert_eq!(
                    seen.last().unwrap()["include"],
                    json!(["message.input_image.image_url"])
                );
            }
        }
        let before = seen.lock().unwrap().len();
        let bad = format!("https://{HOST}/bad-image?secret=never-echo");
        let body = request_body(Some(&bad));
        let received = serde_json::to_vec(&body).unwrap().len();
        let charged = bandwidth.charged_bytes.load(Ordering::Relaxed);
        let failed = client.post(&endpoint).json(&body).send().await.unwrap();
        let status = failed.status();
        assert_eq!(failed.headers()["x-request-id"], failed.headers()["x-tokmo-request-id"]);
        if api == Api::Messages {
            assert_eq!(failed.headers()["x-tokmo-error-code"], "invalid_media");
        }
        let raw = failed.text().await.unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{api:?}: {raw}");
        assert!(!raw.contains("never-echo"));
        let response: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(response["error"]["type"], "invalid_request_error");
        assert_eq!(response["error"]["message"], "The URL did not return image data that matches the response Content-Type. Use a direct URL to a supported image.");
        assert!(response["error"]["param"].is_string());
        if api == Api::Messages {
            assert_eq!(response["type"], "error");
        } else {
            assert_eq!(response["error"]["code"], "invalid_media");
        }
        assert_eq!(seen.lock().unwrap().len(), before);
        assert_eq!(
            bandwidth.charged_bytes.load(Ordering::Relaxed) - charged,
            (received + b"not a PNG".len()) as u64
        );
    }
}

#[test]
fn still_labels_are_hints_but_do_not_bypass_format_checks() {
    use crate::media::{alias, inline_raster_mime};
    let webp = STANDARD.encode(b"RIFF\x10\x00\x00\x00WEBPVP8 ");
    let avif = b"\x00\x00\x00\x14ftypavif\x00\x00\x00\x00mif1";
    assert_eq!(inline_raster_mime(alias("image/jpg"), &webp), "image/webp");
    assert_eq!(inline_raster_mime(alias("image/heif"), &STANDARD.encode(avif)), "image/avif");
    assert!(image_signature("image/avif", avif));
    assert!(!image_signature("image/avif", &avif[..12]));
    assert!(!image_signature("image/avif", b"\x00\x00\x00\x10ftypheicavif"));
    assert_eq!(alias("image/mpo"), "image/jpeg");
    assert_eq!(alias("image/apng"), "image/png");
    assert_eq!(inline_raster_mime(alias("image/gif"), PNG), "image/gif");
}

#[tokio::test]
async fn inline_wrong_raster_label_uses_worker_and_rewrites_unchanged_result() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let path = temp.path().join("media.sock");
    let socket = UnixListener::bind(&path).unwrap();
    let worker = Router::new()
        .route("/image/v1/jobs", post(|req: Request| async move {
            let mime = req.headers()["content-type"].to_str().unwrap().to_owned();
            let bytes = axum::body::to_bytes(req.into_body(), 4096).await.unwrap();
            let id = if mime == "image/png" && bytes == STANDARD.decode(PNG).unwrap() {
                "png"
            } else if mime == "image/jpeg" && bytes.as_ref() == [255,216,255,1,2,3] {
                "jpeg"
            } else {
                return reply(400, &[], Body::from(r#"{"error":"invalid_media"}"#));
            };
            reply(202, &[], Body::from(json!({"id":id}).to_string()))
        }))
        .route("/image/v1/jobs/{id}", get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
            reply(204, &[("x-media-type", if id == "png" {"image/png"} else {"image/jpeg"})], Body::empty())
        }));
    let _worker = Task(tokio::spawn(async move { axum::serve(socket, worker).await.unwrap() }));
    let adapter = Adapter::new(true, false, path.to_str().unwrap(), false).unwrap();
    let scope = "a".repeat(64);
    for (declared, actual, data, ok) in [("image/png","image/jpeg","/9j/AQID",true),
        ("image/jpeg","image/png",PNG,true),("image/png","image/png",PNG,true),
        ("image/x-webp","image/png",PNG,true),
        ("application/octet-stream","image/png",PNG,true),
        ("application/octet-stream","image/jpeg","PGh0bWw+",false),
        ("image/png","image/jpeg","/9j/AA==",false),("image/gif","image/gif",PNG,false)] {
        let mut req = json!({"model":"deepseek-v4.1-flash-1017","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":format!("data:{declared};base64,{data}"),"detail":"high"}}]}]});
        let mut charge = Budget::new(128 * 1024 * 1024).reservation();
        let result = adapter.transform(&mut req,Api::Chat,"worker",Some(&scope),&mut charge).await;
        if ok {
            result.unwrap();
            assert_eq!(req["messages"][0]["content"][0]["image_url"],json!({"url":format!("data:{actual};base64,{data}"),"detail":"high"}));
        } else {
            let err = result.unwrap_err();assert_eq!(err.status,400);assert_eq!(err.param.as_deref(),Some("messages[0].content[0]"));
        }
    }
}


#[tokio::test]
async fn media_policy_rejects_disallowed_video_before_io() {
    use crate::config::{MediaInputs, VideoInput};
    let mut rules: Rules = serde_json::from_str(include_str!("../../../../../configs/backend-bindings.loopback.json")).unwrap();
    rules.validate().unwrap();
    let adapter = Adapter::new(true, true, "/nonexistent-worker", true).unwrap();
    let scope = "b".repeat(64);
    let budget = Budget::new(4096 * 1024 * 1024);
    let mut body = payload(Api::Chat, None, false);
    body["model"] = json!("kimi-k3.1-pro");
    let mut inputs = MediaInputs::default();
    for url in ["https://images.example.test/test-video", "data:video/mp4;base64,AAAA"] {
        body["messages"][0]["content"][0] = json!({"type":"video_url","video_url":{"url":url}});
        let e = adapter.transform_with_policy(&mut body, Api::Chat, "worker", Some(inputs), Some(&scope), &mut budget.reservation()).await.unwrap_err();
        assert_eq!(e.code, "video_not_supported");
    }
    inputs.video_inline = VideoInput::Frames;
    inputs.video_url = VideoInput::Frames;
    body["messages"][0]["content"].as_array_mut().unwrap().push(json!({"type":"video_url","video_url":{"url":"https://images.example.test/test-video"}}));
    let e = adapter.transform_with_policy(&mut body, Api::Chat, "worker", Some(inputs), Some(&scope), &mut budget.reservation()).await.unwrap_err();
    assert_eq!(e.code, "too_many_videos");
    let ds = rules.backend_bindings.get_mut(MODEL).unwrap();
    ds.media_inputs.insert("responses".into(), inputs);
    ds.validate(MODEL).unwrap();
    inputs.video_inline = VideoInput::Native;
    ds.media_inputs.insert("responses".into(), inputs);
    assert!(ds.validate(MODEL).is_err());
}

#[tokio::test]
#[ignore = "requires a local Worker with remote media enabled and synthetic fixtures"]
async fn worker_protocol_matrix() {
    let mut rules: Rules = serde_json::from_str(include_str!("../../../../../configs/backend-bindings.loopback.json")).unwrap();
    rules.install_media_limits().unwrap();
    let (origin, _server) = fixture_origin(Duration::from_secs(8), MAX_VIDEO_BYTES).await;
    let mut adapter = Adapter::new(true, true, &std::env::var("SHIM_TEST_SOCKET").unwrap(), true).unwrap();
    adapter.https.as_mut().unwrap().fixture = Some(origin);
    let budget = Budget::new(4096 * 1024 * 1024);
    let video = STANDARD.encode(std::fs::read(std::env::var("SHIM_TEST_MP4").unwrap()).unwrap());
    let model = "kimi-k3.1-pro";
    for api in [Api::Chat, Api::Responses, Api::Messages] {
        for remote in [false, true] {
            for moving in [false, true] {
                let root = if api == Api::Responses { "input" } else { "messages" };
                let mut b = payload(api, remote.then_some("https://images.example.test/test-image"), false);
                if !remote && !moving {
                    let png = STANDARD.encode(std::fs::read(std::env::var("SHIM_TEST_PNG").unwrap()).unwrap());
                    b = serde_json::from_str(&b.to_string().replace(PNG, &png)).unwrap();
                }
                b["model"] = json!(model);
                if moving {
                    let url = if remote { format!("https://{HOST}/test-video") } else { format!("data:video/mp4;base64,{video}") };
                    b[root][0]["content"][0] = match api {
                        Api::Chat => json!({"type":"video_url","video_url":{"url":url}}),
                        Api::Responses => json!({"type":"input_video","video_url":url}),
                        _ if remote => json!({"type":"video","source":{"type":"url","url":url}}),
                        _ => json!({"type":"video","source":{"type":"base64","media_type":"video/mp4","data":video}}),
                    };
                }
                let prompt = if moving { "What colors fill the first and last frame? Reply with two color names." } else { "What color fills this image? Reply with one word." };
                b[root][0]["content"].as_array_mut().unwrap().push(json!({"type":if api==Api::Responses {"input_text"}else{"text"},"text":prompt}));
                b[if api==Api::Responses {"max_output_tokens"}else{"max_tokens"}] = json!(512);
                crate::backends::prepare::request(&mut b,model,api,&rules.backend_bindings[model],"fixture",&[1;32],&adapter,true,&mut budget.reservation()).await.unwrap();
                let parts = b[root][0]["content"].as_array().unwrap();
                assert_eq!(parts.last().unwrap()["text"],prompt);
                assert!(!b.to_string().contains("https://"));
                if moving && api == Api::Chat {
                    let output=parts[0]["video_url"]["url"].as_str().unwrap();
                    assert!(output.starts_with("data:video/mp4;base64,"));
                    assert_eq!(output.ends_with(&video), !remote);
                } else {
                    let typ = match api {Api::Chat=>"image_url", Api::Responses=>"input_image", _=>"image"};
                    assert_eq!(parts.iter().filter(|p|p["type"]==typ).count(),if moving {8}else{1});
                }
                println!("{} remote={remote} video={moving} OK",api.endpoint());
                if let Ok(dir)=std::env::var("SHIM_TEST_WIRE_DIR") {
                    let name=format!("{api:?}-{remote}-{moving}.json");
                    std::fs::write(std::path::Path::new(&dir).join(name), serde_json::to_vec(&b).unwrap()).unwrap();
                }
            }
        }
    }
}

#[tokio::test]
async fn unified_policy_validates_counts_and_raw_bytes_before_io() {
    let mut rules: Rules = serde_json::from_str(include_str!("../../../../../configs/backend-bindings.loopback.json")).unwrap();
    rules.media_limits.as_mut().unwrap().total_mib = 1;
    rules.install_media_limits().unwrap();
    let policy = rules.backend_bindings[MODEL].media_inputs["chat/completions"];
    let scope = "b".repeat(64);
    let adapter = Adapter::new(true, true, "/nonexistent-worker", true).unwrap();
    let budget = Budget::new(4096 * 1024 * 1024);
    for (count, bytes, code) in [(601, 1, "too_many_images"), (2, 524289, "media_too_large"), (600, 1, "media_worker_unavailable")] {
        let mut b = payload(Api::Chat, None, false);
        b["model"] = json!("glm-5.3-flash");
        let url = format!("data:image/png;base64,{}", STANDARD.encode(vec![1; bytes]));
        b["messages"][0]["content"] = Value::Array(vec![json!({"type":"image_url","image_url":{"url":url}});count]);
        let err = adapter.transform_with_policy(&mut b, Api::Chat, "remote-images-worker", Some(policy), Some(&scope), &mut budget.reservation()).await.unwrap_err();
        assert_eq!(err.code, code);
    }
    rules.media_limits.as_mut().unwrap().max_images = 601;
    assert!(rules.install_media_limits().is_err());
}

#[tokio::test]
async fn flash_1017_remote_image_burst_fits_reviewed_request_budget() {
    use crate::config::{MediaInputs, MediaLimits};
    let (origin, _server) = fixture_origin(Duration::from_secs(5), MAX_BYTES).await;
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let path = temp.path().join("media.sock");
    let worker = Router::new()
        .route("/image/health", get(remote_worker_health))
        .route("/image/v1/jobs", post(worker_submit))
        .route(
            "/image/v1/jobs/fixture",
            get(|| async {
                reply(
                    200,
                    &[("content-type", "image/png"), ("x-media-changed", "1")],
                    Body::from(STANDARD.decode(PNG).unwrap()),
                )
            }),
        );
    let socket = UnixListener::bind(&path).unwrap();
    let _worker = Task(tokio::spawn(async move {
        axum::serve(socket, worker).await.unwrap()
    }));
    let mut adapter = Adapter::new(true, false, path.to_str().unwrap(), true).unwrap();
    adapter.https.as_mut().unwrap().fixture = Some(origin);
    let scope = "a".repeat(64);
    let policy = Some(MediaInputs {
        image_inline: true,
        image_url: true,
        limits: Some(MediaLimits {
            max_images: 600,
            max_videos: 1,
            image_mib: 128,
            video_mib: 150,
            total_mib: 150,
            body_mib: 256,
        }),
        ..Default::default()
    });
    // A tiny URL still reserves the conversion scratch space before the first I/O.
    // Poll all requests on the same runtime thread so they overlap at admission.
    let budget = Budget::new(16384 << 20);
    let jobs = (0..40).map(|_| async {
        let mut body = payload(Api::Chat, Some(&format!("https://{HOST}/png")), false);
        body["model"] = json!(MODEL);
        let mut req = budget.reservation();
        req.resize(65536).unwrap();
        adapter
            .transform_with_policy(
                &mut body,
                Api::Chat,
                "worker",
                policy,
                Some(&scope),
                &mut req,
            )
            .await
            .unwrap();
        assert!(
            body["messages"][0]["content"][0]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
    });
    futures_util::future::join_all(jobs).await;
    assert_eq!(budget.used(), 0);
}
