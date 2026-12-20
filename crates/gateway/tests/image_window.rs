// Unix-socket worker double. No model, customer data or real codecs are used.
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use tokio::net::UnixListener;
use tokmo_gateway::{
    config::{MediaInputs, MediaLimits},
    media::Adapter,
    protocol::Api,
    transport::budget::Budget,
};
fn policy() -> MediaInputs {
    MediaInputs {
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
    }
}

const MODEL: &str = "deepseek-v4.1-flash-1214";
#[derive(Default)]
struct Worker {
    peak: AtomicUsize,
    active: AtomicUsize,
    retries: AtomicUsize,
    fail: bool,
    delay_ms: u64,
}
async fn submit(
    State(w): State<Arc<Worker>>,
    bytes: Bytes,
) -> (StatusCode, Json<serde_json::Value>) {
    let id = bytes[3];
    if w.fail && id == 3 && w.retries.fetch_add(1, SeqCst) == 0 {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"media_queue_full"})),
        );
    }
    if w.fail && (id == 4 || id == 5) {
        if id == 4 {
            tokio::time::sleep(Duration::from_millis(12)).await;
        }
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid_media"})),
        );
    }
    (StatusCode::ACCEPTED, Json(json!({"id":id.to_string()})))
}
async fn result(
    State(w): State<Arc<Worker>>,
    Path(id): Path<u8>,
) -> ([(&'static str, &'static str); 1], Vec<u8>) {
    let n = w.active.fetch_add(1, SeqCst) + 1;
    w.peak.fetch_max(n, SeqCst);
    let ms = if w.delay_ms == 0 {
        12 - u64::from(id % 4) * 2
    } else {
        w.delay_ms
    };
    tokio::time::sleep(Duration::from_millis(ms)).await;
    w.active.fetch_sub(1, SeqCst);
    (
        [("content-type", "image/jpeg")],
        vec![255, 216, 255, id, 42, 255, 217],
    )
}

async fn run(model: &str, count: u8, mib: usize, fail: bool, delay_ms: u64) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("jobs");
    let listener = UnixListener::bind(&socket).unwrap();
    let state = Arc::new(Worker {
        fail,
        delay_ms,
        ..Worker::default()
    });
    let router = Router::new()
        .route("/image/v1/jobs", post(submit))
        .route("/image/v1/jobs/{id}", get(result))
        .with_state(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let media = Adapter::new(true, false, socket.to_str().unwrap(), false).unwrap();
    let parts: Vec<_> = (0..count)
        .map(|id| {
            json!({"type":"image_url","image_url":{
        "url":format!("data:image/jpeg;base64,{}", STANDARD.encode([255,216,255,id,255,217]))}})
        })
        .collect();
    let mut body = json!({"model":model,"messages":[{"role":"user","content":parts}]});
    let budget = Budget::new(mib << 20);
    let now = Instant::now();
    let response = media
        .transform_with_policy(
            &mut body,
            Api::Chat,
            if model == "glm-5.3-flash" {
                "remote-images-worker"
            } else {
                "worker"
            },
            Some(policy()),
            Some(&"a".repeat(64)),
            &mut budget.reservation(),
        )
        .await;
    let elapsed = now.elapsed().as_millis();
    assert_eq!(budget.used(), 0);
    if fail {
        let err = response.unwrap_err();
        assert_eq!(state.retries.load(SeqCst), 2);
        assert_eq!(err.param.as_deref(), Some("messages[0].content[4]"));
        assert_eq!(err.code, "invalid_media");
    } else {
        response.unwrap();
        for id in 0..count {
            assert_eq!(
                body["messages"][0]["content"][id as usize]["image_url"]["url"],
                format!(
                    "data:image/jpeg;base64,{}",
                    STANDARD.encode([255, 216, 255, id, 42, 255, 217])
                )
            );
        }
    }
    server.abort();
    let peak = state.peak.load(SeqCst);
    eprintln!("n={count} delay={delay_ms}ms capacity={mib}MiB peak={peak} elapsed={elapsed}ms");
    peak
}

#[tokio::test]
async fn ordered_inline_batch_respects_budget_model_and_errors() {
    let expanded = std::env::var("SHIM_MEDIA_IMAGE_CAPACITY").as_deref() == Ok("64");
    let width = std::env::var("SHIM_MEDIA_IMAGE_WINDOW")
        .ok()
        .and_then(|x| x.parse::<usize>().ok())
        .unwrap_or(if expanded { 8 } else { 4 });
    for model in [
        MODEL,
        "deepseek-v4.1-flash-1017",
        "glm-5.3-flash",
        "kimi-k3.1-pro",
    ] {
        let peak = run(model, 17, 24576, false, 0).await;
        assert!(peak <= width && (width == 1 || peak > 1), "{model} {peak}");
    }
    assert_eq!(run(MODEL, 12, 24, false, 0).await, 1);
    let shared = std::env::var("SHIM_MEDIA_SHARED_IMAGE_WINDOW")
        .ok().and_then(|x| x.parse::<usize>().ok()).unwrap_or(4);
    if width.min(shared) >= 4 {
        run(MODEL, 12, 512, true, 0).await;
    }
}

#[tokio::test]
#[ignore = "timing comparison with the same synthetic worker and a configurable window"]
async fn delayed_images() {
    for n in [1, 12, 32, 40] {
        run(MODEL, n, 1024, false, 230).await;
    }
    let started = Instant::now();
    tokio::join!(
        run(MODEL, 32, 1024, false, 230),
        run(MODEL, 32, 1024, false, 230),
        run(MODEL, 32, 1024, false, 230),
        run(MODEL, 32, 1024, false, 230)
    );
    eprintln!("four_elapsed={}ms", started.elapsed().as_millis());
}

#[tokio::test]
#[ignore = "requires a local test media worker and synthetic PNG fixtures"]
async fn local_worker() {
    let root = std::path::PathBuf::from(std::env::var("SHIM_FIXTURE_DIR").unwrap());
    let socket = root.join("jobs.sock");
    let media = Adapter::new(true, false, socket.to_str().unwrap(), false).unwrap();
    let budget = Budget::new(4096usize << 20);
    for (run, model) in [MODEL, "glm-5.3-flash", "kimi-k3.1-pro"]
        .into_iter()
        .enumerate()
    {
        let parts:Vec<_>=(run*32..run*32+32).map(|id| {
            let input=std::fs::read(root.join("fixtures").join(format!("{id}.png"))).unwrap();
            json!({"type":"image_url","image_url":{"url":format!("data:image/png;base64,{}",STANDARD.encode(input))}})
        }).collect();
        let raw = json!({"model":model,"messages":[{"role":"user","content":parts}]});
        let mut expected = None;
        for round in ["cold", "hot"] {
            let mut body = raw.clone();
            let now = Instant::now();
            let owner = if model == "glm-5.3-flash" {
                "remote-images-worker"
            } else {
                "worker"
            };
            media
                .transform_with_policy(
                    &mut body,
                    Api::Chat,
                    owner,
                    Some(policy()),
                    Some(&"a".repeat(64)),
                    &mut budget.reservation(),
                )
                .await
                .unwrap();
            let elapsed = now.elapsed().as_millis();
            assert_eq!(budget.used(), 0);
            assert_eq!(body["messages"][0]["content"].as_array().unwrap().len(), 32);
            if let Some(previous) = expected {
                assert!(previous == body);
            }
            eprintln!("real-worker model={model} round={round} elapsed_ms={elapsed}");
            expected = Some(body);
        }
    }
}

#[tokio::test]
#[ignore = "requires a dedicated media socket and 128 synthetic PNGs"]
async fn mixed_workers() {
    let root = std::path::PathBuf::from(std::env::var("SHIM_FIXTURE_DIR").unwrap());
    let media = Adapter::new(true, false, root.join("jobs.sock").to_str().unwrap(), false).unwrap();
    let budget = Budget::new(4096usize << 20);
    let models = [
        MODEL,
        "glm-5.3-flash",
        "kimi-k3.1-pro",
        "deepseek-v4.1-flash-1017",
    ];
    let jobs:Vec<_>=models.into_iter().enumerate().map(|(run,model)| {
        let parts:Vec<_>=(run*32..run*32+32).map(|id| {
            let input=std::fs::read(root.join("fixtures").join(format!("{id}.png"))).unwrap();
            json!({"type":"image_url","image_url":{"url":format!("data:image/png;base64,{}",STANDARD.encode(input))}})
        }).collect();
        (model,json!({"model":model,"messages":[{"role":"user","content":parts}]}))
    }).collect();
    let now = Instant::now();
    futures_util::future::join_all(jobs.into_iter().map(|(model, mut body)| {
        let media = &media;
        let budget = &budget;
        async move {
            let owner = if model == "glm-5.3-flash" {
                "remote-images-worker"
            } else {
                "worker"
            };
            media
                .transform_with_policy(
                    &mut body,
                    Api::Chat,
                    owner,
                    Some(policy()),
                    Some(&"b".repeat(64)),
                    &mut budget.reservation(),
                )
                .await
                .unwrap();
            assert_eq!(body["messages"][0]["content"].as_array().unwrap().len(), 32);
            eprintln!(
                "mixed model={model} elapsed_ms={}",
                now.elapsed().as_millis()
            );
        }
    }))
    .await;
    assert_eq!(budget.used(), 0);
}
