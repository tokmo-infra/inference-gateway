use axum::{Router, body::Body, extract::ConnectInfo, routing::get};
use std::{
    convert::Infallible,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, Semaphore, watch},
    time::timeout,
};
use tokmo_gateway::transport::{http_accept::serve, listener::Peer, metrics::Metrics};

const LIMIT: Duration = Duration::from_secs(5);

async fn wait_until(mut check: impl FnMut() -> bool) {
    timeout(LIMIT, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}

fn router() -> Router {
    Router::new().route(
        "/peer",
        get(|ConnectInfo(peer): ConnectInfo<Peer>| async move {
            assert_ne!(std::thread::current().name(), Some("shim-accept"));
            peer.0.to_string()
        }),
    )
}

// This is the original failure mode: one saturated worker must not prevent
// acceptance. Pending worker tasks must still consume the shared socket quota.
#[test]
fn busy_worker_does_not_stall_accept_and_pending_is_bounded() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let metrics = Arc::new(Metrics::default());
    let slots = Arc::new(Semaphore::new(8));
    let (stop, shutdown) = watch::channel(false);
    let (addresses, server) = runtime.block_on(async {
        let a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addresses = [a.local_addr().unwrap(), b.local_addr().unwrap()];
        let server = tokio::spawn(serve(
            vec![(a, router()), (b, router())],
            slots.clone(),
            metrics.clone(),
            shutdown,
        ));
        let client = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .timeout(LIMIT)
            .build()
            .unwrap();
        client
            .get(format!("http://{}/peer", addresses[0]))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        wait_until(|| slots.available_permits() == 8).await;
        (addresses, server)
    });
    let before = metrics.http_accepted.load(Ordering::Relaxed);
    let (entered, blocked) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    runtime.spawn(async move {
        entered.send(()).unwrap();
        let _ = wait.recv_timeout(LIMIT);
    });
    blocked.recv_timeout(LIMIT).unwrap();
    let sockets: Vec<_> = (0..32)
        .map(|i| std::net::TcpStream::connect_timeout(&addresses[i % 2], LIMIT).unwrap())
        .collect();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while (metrics.http_accepted.load(Ordering::Relaxed) != before + 32
        || metrics.http_rejected.load(Ordering::Relaxed) != 24
        || metrics.http_pending.load(Ordering::Relaxed) != 8)
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(metrics.http_accepted.load(Ordering::Relaxed), before + 32);
    assert_eq!(metrics.http_pending.load(Ordering::Relaxed), 8);
    assert_eq!(metrics.http_rejected.load(Ordering::Relaxed), 24);
    assert_eq!(slots.available_permits(), 0);
    stop.send_replace(true);
    release.send(()).unwrap();
    drop(sockets);
    runtime.block_on(async {
        timeout(LIMIT, server).await.unwrap().unwrap().unwrap();
    });
    assert_eq!(slots.available_permits(), 8);
    assert_eq!(metrics.http_pending.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn peer_keepalive_http2_and_cancellation_work() {
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let metrics = Arc::new(Metrics::default());
    let slots = Arc::new(Semaphore::new(8));
    let (_stop, shutdown) = watch::channel(false);
    let server = tokio::spawn(serve(
        vec![(socket, router())],
        slots.clone(),
        metrics.clone(),
        shutdown,
    ));
    let client = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .timeout(LIMIT)
        .build()
        .unwrap();
    let url = format!("http://{address}/peer");
    let first = client.get(&url).send().await.unwrap().text().await.unwrap();
    let second = client.get(&url).send().await.unwrap().text().await.unwrap();
    assert_eq!(first, second, "HTTP/1 keepalive must preserve peer address");
    assert_eq!(metrics.http_accepted.load(Ordering::Relaxed), 1);
    let tcp = TcpStream::connect(address).await.unwrap();
    let peer = tcp.local_addr().unwrap().to_string();
    let (mut sender, connection) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(tcp),
    )
    .await
    .unwrap();
    let connection = tokio::spawn(connection);
    for _ in 0..2 {
        let response = sender
            .send_request(
                http::Request::builder()
                    .uri(&url)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            axum::body::to_bytes(Body::new(response.into_body()), 1024)
                .await
                .unwrap(),
            peer.as_bytes()
        );
    }
    drop(client);
    drop(sender);
    connection.abort();
    // Cancelling the supervising future must close its detached accept thread too.
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    wait_until(|| slots.available_permits() == 8).await;
    timeout(LIMIT, async {
        while TcpStream::connect(address).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shutdown_closes_idle_sockets_and_drains_sse_after_other_task_panics() {
    let release = Arc::new(Notify::new());
    let routes = router()
        .route(
            "/panic",
            get(|| async {
                panic!("intentional connection failure");
                #[allow(unreachable_code)]
                ""
            }),
        )
        .route(
            "/sse",
            get({
                let release = release.clone();
                move || async move {
                    Body::from_stream(async_stream::stream! {
                        yield Ok::<_, Infallible>(bytes::Bytes::from_static(b"first\n"));
                        release.notified().await;
                        yield Ok(bytes::Bytes::from_static(b"done\n"));
                    })
                }
            }),
        );
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let metrics = Arc::new(Metrics::default());
    let slots = Arc::new(Semaphore::new(8));
    let (stop, shutdown) = watch::channel(false);
    let mut server = tokio::spawn(serve(
        vec![(socket, routes)],
        slots.clone(),
        metrics.clone(),
        shutdown,
    ));
    let client = reqwest::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .timeout(LIMIT)
        .build()
        .unwrap();
    let mut sse = client
        .get(format!("http://{address}/sse"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse.chunk().await.unwrap().unwrap(), "first\n");
    assert!(
        client
            .get(format!("http://{address}/panic"))
            .send()
            .await
            .is_err()
    );
    wait_until(|| metrics.http_task_failed.load(Ordering::Relaxed) == 1).await;
    assert_eq!(
        client
            .get(format!("http://{address}/peer"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let idle = TcpStream::connect(address).await.unwrap();
    wait_until(|| metrics.http_accepted.load(Ordering::Relaxed) >= 4).await;
    stop.send_replace(true);
    timeout(LIMIT, async {
        while TcpStream::connect(address).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        timeout(Duration::from_millis(50), &mut server)
            .await
            .is_err()
    );
    release.notify_one();
    assert_eq!(sse.text().await.unwrap(), "done\n");
    timeout(LIMIT, server).await.unwrap().unwrap().unwrap();
    drop(idle);
    assert_eq!(slots.available_permits(), 8);
    assert_eq!(metrics.http_pending.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn http1_upgrade_keeps_connection_permit() {
    let route = Router::new().route(
        "/upgrade",
        get(|mut request: axum::extract::Request| async move {
            let upgrade = hyper::upgrade::on(&mut request);
            tokio::spawn(async move {
                let mut io = hyper_util::rt::TokioIo::new(upgrade.await.unwrap());
                let mut data = [0; 4];
                io.read_exact(&mut data).await.unwrap();
                io.write_all(&data).await.unwrap();
            });
            (
                http::StatusCode::SWITCHING_PROTOCOLS,
                [("connection", "upgrade"), ("upgrade", "echo")],
            )
        }),
    );
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let slots = Arc::new(Semaphore::new(1));
    let (stop, shutdown) = watch::channel(false);
    let server = tokio::spawn(serve(
        vec![(socket, route)],
        slots.clone(),
        Arc::new(Metrics::default()),
        shutdown,
    ));
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(b"GET /upgrade HTTP/1.1\r\nHost: localhost\r\nConnection: upgrade\r\nUpgrade: echo\r\n\r\n").await.unwrap();
    let mut headers = Vec::new();
    timeout(LIMIT, async {
        while !headers.ends_with(b"\r\n\r\n") {
            headers.push(stream.read_u8().await.unwrap());
        }
    })
    .await
    .unwrap();
    assert!(headers.starts_with(b"HTTP/1.1 101"));
    assert_eq!(slots.available_permits(), 0);
    stream.write_all(b"ping").await.unwrap();
    let mut data = [0; 4];
    timeout(LIMIT, stream.read_exact(&mut data))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&data, b"ping");
    drop(stream);
    wait_until(|| slots.available_permits() == 1).await;
    stop.send_replace(true);
    timeout(LIMIT, server).await.unwrap().unwrap().unwrap();
}
