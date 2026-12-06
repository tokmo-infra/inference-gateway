//! Run the openssl subprocess in its own test binary, isolated from the
//! ledger unit tests' short-lived, nonblocking file locks.
use axum::{Router, body::Body, http::header, routing::get};
use axum_server::tls_rustls::RustlsConfig;
use bytes::Bytes;
use std::{convert::Infallible, process::Command, sync::Arc, time::Duration};
use tokio::{
    net::TcpStream,
    sync::{Notify, watch},
    time::timeout,
};
use tokmo_gateway::transport::{
    listener::TlsLimit,
    tls::{ListenerCount, Timeouts, serve},
};

#[tokio::test]
async fn failed_connection_does_not_drop_listener_or_sse() {
    check_connection_failure(false).await;
}

#[tokio::test]
async fn failed_connection_does_not_abort_sse_during_drain() {
    check_connection_failure(true).await;
}

async fn check_connection_failure(during_drain: bool) {
    #[allow(deprecated)] // Match the provider selected by the gateway.
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("cert.conf"),
        "[req]\nprompt=no\ndistinguished_name=dn\nx509_extensions=ext\n[dn]\nCN=localhost\n[ext]\nsubjectAltName=IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n",
    )
    .unwrap();
    let cert = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-config",
            "cert.conf",
            "-keyout",
            "tls.key",
            "-out",
            "tls.crt",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        cert.status.success(),
        "{}",
        String::from_utf8_lossy(&cert.stderr)
    );
    let cert_path = dir.path().join("tls.crt");
    let tls = RustlsConfig::from_pem_file(&cert_path, dir.path().join("tls.key"))
        .await
        .unwrap();
    let limit = Duration::from_secs(5);
    let client = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .pool_max_idle_per_host(0)
        .timeout(limit)
        .add_root_certificate(
            reqwest::Certificate::from_pem(&std::fs::read(cert_path).unwrap()).unwrap(),
        )
        .build()
        .unwrap();

    let release_sse = Arc::new(Notify::new());
    let entered_failure = Arc::new(Notify::new());
    let release_failure = Arc::new(Notify::new());
    let router = Router::new()
        .route("/ok", get(|| async { "ok" }))
        .route(
            "/sse",
            get({
                let release_sse = release_sse.clone();
                move || async move {
                    let body = async_stream::stream! {
                        yield Ok::<_, Infallible>(Bytes::from_static(b"data: first\n\n"));
                        release_sse.notified().await;
                        yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
                    };
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        Body::from_stream(body),
                    )
                }
            }),
        )
        .route(
            "/failure",
            get({
                let entered_failure = entered_failure.clone();
                let release_failure = release_failure.clone();
                move || async move {
                    entered_failure.notify_one();
                    release_failure.notified().await;
                    panic!("intentional test connection panic");
                    #[allow(unreachable_code)]
                    "unreachable"
                }
            }),
        );
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let base = format!("https://{address}");
    let (shutdown, watch) = watch::channel(false);
    let listening = ListenerCount::default();
    let start = |socket| {
        tokio::spawn(serve(
            socket,
            tls.clone(),
            TlsLimit::new(8, 8),
            Timeouts {
                handshake: limit,
                first_request: None,
                keepalive: limit,
            },
            router.clone(),
            watch.clone(),
            listening.clone(),
        ))
    };
    assert!(!listening.all_up(0));
    let mut listener = start(socket);
    let mut sse = client.get(format!("{base}/sse")).send().await.unwrap();
    assert_eq!(sse.status(), 200);
    assert_eq!(sse.chunk().await.unwrap().unwrap(), "data: first\n\n");
    assert!(listening.all_up(1));
    assert!(!listening.all_up(2));

    // A bound but unserved socket does not count. Cancellation must release
    // just this listener's count while the original SSE keeps streaming.
    let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let second_url = format!("https://{}/ok", second.local_addr().unwrap());
    assert!(!listening.all_up(2));
    let second = start(second);
    assert_eq!(client.get(second_url).send().await.unwrap().status(), 200);
    assert!(listening.all_up(2));
    second.abort();
    assert!(second.await.unwrap_err().is_cancelled());
    assert!(listening.all_up(1));

    let failure = tokio::spawn(client.get(format!("{base}/failure")).send());
    timeout(limit, entered_failure.notified()).await.unwrap();
    if during_drain {
        shutdown.send_replace(true);
        // The listener must have dropped its accept socket before we cause the panic.
        timeout(limit, async {
            while TcpStream::connect(address).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    release_failure.notify_one();
    let err = timeout(limit, failure).await.unwrap().unwrap().unwrap_err();
    assert!(!err.is_timeout(), "panicked connection should be closed");
    if during_drain {
        assert!(
            !listening.all_up(1),
            "no listener accepting during SSE drain"
        );
        assert!(
            timeout(Duration::from_millis(100), &mut listener)
                .await
                .is_err(),
            "the listener must keep draining the other connection"
        );
    } else {
        // A fresh connection must still get service after the panic.
        let health = client.get(format!("{base}/ok")).send().await.unwrap();
        assert_eq!(health.text().await.unwrap(), "ok");
        assert!(listening.all_up(1));
    }
    release_sse.notify_one();
    assert_eq!(sse.text().await.unwrap(), "data: [DONE]\n\n");
    shutdown.send_replace(true);
    timeout(limit, listener).await.unwrap().unwrap().unwrap();
    assert!(!listening.all_up(1));
}
