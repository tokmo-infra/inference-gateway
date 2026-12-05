//! Loopback-only synthetic capacity harness. It cannot target a production model endpoint.
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    response::IntoResponse,
    routing::{get, post},
    serve::ListenerExt,
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::time::Instant;
type Error = Box<dyn std::error::Error + Send + Sync>;
#[derive(Clone)]
struct Backend {
    hold: Duration,
    interval: Duration,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    events: Arc<AtomicUsize>,
}
struct Active(Arc<AtomicUsize>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
async fn backend(
    State(state): State<Backend>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    if body["model"] != "capacity-fixture" {
        return http::StatusCode::BAD_REQUEST.into_response();
    }
    let count = state.active.fetch_add(1, Ordering::Relaxed) + 1;
    state.peak.fetch_max(count, Ordering::Relaxed);
    let guard = Active(state.active.clone());
    let stream = async_stream::stream! {
        let _guard=guard;let end=Instant::now()+state.hold;
        let chunk=Bytes::from_static(b"data: {\"id\":\"probe\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"probe\"},\"finish_reason\":null}]}\n\n");
        loop {state.events.fetch_add(1, Ordering::Relaxed);yield Ok::<Bytes,std::io::Error>(chunk.clone());if Instant::now()>=end{break}tokio::time::sleep(state.interval).await;}
        yield Ok(Bytes::from_static(b"data: {\"id\":\"probe\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"));
    };
    (
        [("content-type", "text/event-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}
fn arg(name: &str, default: &str) -> String {
    std::env::args()
        .collect::<Vec<_>>()
        .windows(2)
        .find(|a| a[0] == name)
        .map_or_else(|| default.into(), |a| a[1].clone())
}
fn main() -> Result<(), Error> {
    let threads: usize = arg("--threads", "16").parse()?;
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()?
        .block_on(run())
}
async fn run() -> Result<(), Error> {
    if arg("--mode", "client") == "backend" {
        let addr: SocketAddr = arg("--listen", "127.0.0.1:18082").parse()?;
        if !addr.ip().is_loopback() {
            return Err("capacity backend must bind loopback".into());
        }
        let state = Backend {
            hold: Duration::from_secs(arg("--hold-seconds", "40").parse()?),
            interval: Duration::from_millis(arg("--interval-ms", "50").parse()?),
            active: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
            events: Arc::new(AtomicUsize::new(0)),
        };
        let router=Router::new().route("/v1/chat/completions",post(backend)).route("/stats",get(|State(s):State<Backend>|async move{Json(json!({"active":s.active.load(Ordering::Relaxed),"peak":s.peak.load(Ordering::Relaxed),"events":s.events.load(Ordering::Relaxed)}))})).with_state(state);
        let socket = if addr.is_ipv4() {
            tokio::net::TcpSocket::new_v4()?
        } else {
            tokio::net::TcpSocket::new_v6()?
        };
        socket.set_reuseaddr(true)?;
        socket.bind(addr)?;
        let listener = socket.listen(4096)?.tap_io(|stream| {
            let _ = stream.set_nodelay(true);
        });
        axum::serve(listener, router).await?;
        return Ok(());
    }
    let base = arg("--url", "http://127.0.0.1:18083");
    let parsed = url::Url::parse(&base)?;
    if !parsed
        .host_str()
        .and_then(|s| s.parse::<std::net::IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback())
    {
        return Err("capacity client must target loopback".into());
    }
    let count: usize = arg("--concurrency", "10000").parse()?;
    let size: usize = arg("--input-bytes", "1024").parse()?;
    let ramp: f64 = arg("--ramp-seconds", "5").parse()?;
    if count == 0 || count > 50000 || size > 8 * 1024 * 1024 || !ramp.is_finite() || ramp < 0. {
        return Err("invalid capacity parameters".into());
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .http1_only()
        .tcp_nodelay(true)
        .pool_max_idle_per_host(0)
        .timeout(Duration::from_secs(180))
        .build()?;
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut tasks = tokio::task::JoinSet::new();
    let start = Instant::now();
    let payload = Bytes::from(serde_json::to_vec(
        &json!({"model":"capacity-fixture","messages":[{"role":"user","content":"x".repeat(size)}],"stream":true,"max_tokens":1024}),
    )?);
    for i in 0..count {
        let (client, active, peak, payload) = (
            client.clone(),
            active.clone(),
            peak.clone(),
            payload.clone(),
        );
        let url = format!("{base}/v1/chat/completions");
        tasks.spawn(async move {
            tokio::time::sleep_until(
                start + Duration::from_secs_f64(ramp * i as f64 / count as f64),
            )
            .await;
            let began = Instant::now();
            let mut res = client
                .post(url)
                .header("content-type", "application/json")
                .body(payload)
                .send()
                .await
                .map_err(|_| "request failed")?;
            if res.status() != 200 {
                return Err("HTTP status failure");
            }
            let in_flight = active.fetch_add(1, Ordering::Relaxed) + 1;
            peak.fetch_max(in_flight, Ordering::Relaxed);
            let _guard = Active(active);
            let mut pending = Vec::new();
            let mut first = None;
            let mut done = false;
            let mut bytes = 0u64;
            while let Some(chunk) = res.chunk().await.map_err(|_| "read failed")? {
                bytes += chunk.len() as u64;
                pending.extend_from_slice(&chunk);
                if first.is_none() && pending.windows(17).any(|w| w == b"\"content\":\"probe\"") {
                    first = Some(began.elapsed().as_secs_f64());
                }
                if pending.windows(6).any(|w| w == b"[DONE]") {
                    done = true;
                }
                if pending.windows(8).any(|w| w == b"\"error\":") {
                    return Err("stream error");
                }
                if pending.len() > 256 {
                    pending.drain(..pending.len() - 256);
                }
            }
            if !done {
                return Err("no successful terminal");
            }
            Ok((
                first.ok_or("no first content")?,
                began.elapsed().as_secs_f64(),
                bytes,
            ))
        });
    }
    let mut first = Vec::new();
    let mut durations = Vec::new();
    let mut bytes = 0u64;
    let mut failures = std::collections::BTreeMap::<String, usize>::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Ok((ttft, duration, total))) => {
                first.push(ttft);
                durations.push(duration);
                bytes += total;
            }
            Ok(Err(e)) => *failures.entry(e.into()).or_default() += 1,
            Err(_) => *failures.entry("task failed".into()).or_default() += 1,
        }
    }
    first.sort_by(f64::total_cmp);
    let quantile = |p: f64| {
        first
            .get(((first.len().saturating_sub(1)) as f64 * p) as usize)
            .copied()
    };
    let output = json!({"concurrency":count,"input_bytes":size,"ramp_seconds":ramp,"success":first.len(),"failures":failures,"peak_inflight":peak.load(Ordering::Relaxed),"elapsed_seconds":start.elapsed().as_secs_f64(),"ttft_seconds":{"mean":if first.is_empty(){None}else{Some(first.iter().sum::<f64>()/first.len()as f64)},"p50":quantile(0.5),"p90":quantile(0.9),"p99":quantile(0.99),"max":first.last()},"received_bytes":bytes,"passed":first.len()==count&&peak.load(Ordering::Relaxed)==count});
    let path = arg("--output", "capacity-result.json");
    std::fs::write(path, serde_json::to_vec_pretty(&output)?)?;
    println!("{output}");
    if first.len() != count || peak.load(Ordering::Relaxed) != count {
        return Err("capacity gate failed".into());
    }
    Ok(())
}
