use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Semaphore;
use tokmo_gateway::{
    config::Rules,
    history::Cluster,
    media,
    transport::{self, App, budget::Budget, metrics::Metrics},
};
type Error = Box<dyn std::error::Error + Send + Sync>;
fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.into())
}
fn number(name: &str, default: usize, min: usize, max: usize) -> Result<usize, Error> {
    let value = env(name, &default.to_string()).parse::<usize>()?;
    if !(min..=max).contains(&value) {
        return Err(format!("invalid {name}").into());
    }
    Ok(value)
}
fn key(name: &str) -> Result<Vec<u8>, Error> {
    let path = std::env::var(name).map_err(|_| format!("missing {name}"))?;
    let data = std::fs::read(path)?;
    if !(32..=4096).contains(&data.len()) {
        return Err(format!("invalid {name} size").into());
    }
    Ok(data)
}
fn load_rules(path: &Path) -> Result<Rules, Error> {
    let data = std::fs::read(path)?;
    let rules: Rules = serde_json::from_slice(&data)?;
    rules.validate()?;
    // Unported legacy routes must fail at startup, never silently select another model.
    if rules.backend_bindings.is_empty()
        || rules
            .model_routes
            .keys()
            .any(|m| !rules.backend_bindings.contains_key(m))
    {
        return Err(
            "Rust gateway requires an explicit validated binding for every model route".into(),
        );
    }
    Ok(rules)
}
fn client(connect_seconds: u64) -> Result<reqwest::Client, Error> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(connect_seconds))
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(512)
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30));
    // reqwest 0.12.28 otherwise installs a hidden 30s TCP_USER_TIMEOUT.
    // It overrides keepalive retries and can abort a recoverable SSE stream.
    // Keep connection liveness checks; model read/total deadlines live in transport.
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    {
        builder = builder.tcp_user_timeout(None);
    }
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        for cert in reqwest::Certificate::from_pem_bundle(&std::fs::read(path)?)? {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder.build()?)
}

#[cfg(all(test, target_os = "linux"))]
mod client_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn upstream_socket_keeps_liveness_without_hidden_user_timeout() {
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = client(10).unwrap();
        let request = tokio::spawn(async move {
            client
                .get(format!("http://127.0.0.1:{port}/"))
                .send()
                .await
                .unwrap()
        });
        let (mut upstream, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 4096];
        assert!(upstream.read(&mut bytes).await.unwrap() > 0);
        let mut checked = false;
        for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
            let Ok(fd) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            // Inspect our own connected socket without taking ownership of it.
            unsafe {
                let mut peer: libc::sockaddr_in = std::mem::zeroed();
                let mut size = std::mem::size_of_val(&peer) as libc::socklen_t;
                if libc::getpeername(fd, (&mut peer as *mut libc::sockaddr_in).cast(), &mut size)
                    != 0
                    || peer.sin_family != libc::AF_INET as u16
                    || u16::from_be(peer.sin_port) != port
                {
                    continue;
                }
                for (level, option, expected) in [
                    (libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 0),
                    (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
                ] {
                    let mut value: libc::c_int = -1;
                    let mut size = std::mem::size_of_val(&value) as libc::socklen_t;
                    assert_eq!(
                        libc::getsockopt(
                            fd,
                            level,
                            option,
                            (&mut value as *mut libc::c_int).cast(),
                            &mut size
                        ),
                        0
                    );
                    assert_eq!(value, expected);
                }
                checked = true;
                break;
            }
        }
        assert!(checked, "actual upstream socket must be inspected");
        upstream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
            .await
            .unwrap();
        assert_eq!(request.await.unwrap().text().await.unwrap(), "OK");
    }
}
fn main() -> Result<(), Error> {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!(
            "tokmo-gateway {} {}",
            env!("CARGO_PKG_VERSION"),
            option_env!("SHIM_GIT_COMMIT").unwrap_or("development")
        );
        return Ok(());
    }
    // Pin one TLS provider so dependency feature unification cannot change it.
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let workers = number(
        "SHIM_RUNTIME_THREADS",
        number("SHIM_WORKERS", 32, 1, 128)?,
        1,
        128,
    )?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(workers)
        .thread_name("shim-io")
        .enable_all()
        .build()?;
    runtime.block_on(run(workers))
}
async fn run(workers: usize) -> Result<(), Error> {
    let path = PathBuf::from(env("SHIM_RULES_PATH", "/opt/shim/shim_rules.json"));
    let rules = load_rules(&path)?;
    let tenant = std::env::var("SHIM_BINDING_TENANT")?;
    if tenant.trim().is_empty() {
        return Err("empty trusted tenant".into());
    }
    let binding_key = key("SHIM_BINDING_KEY_FILE")?;
    let cluster = if env("SHIM_HISTORY_ENABLE", "0") == "1" {
        let identity = match env("SHIM_HISTORY_IDENTITY", "signed").as_str() {
            "signed" => Some(key("SHIM_HISTORY_IDENTITY_KEY_FILE")?),
            "tenant-bearer" | "bearer" => None,
            _ => return Err("invalid history identity mode".into()),
        };
        Some(
            Cluster::new(
                PathBuf::from(env("SHIM_HISTORY_DIR", "/var/lib/shim-history")),
                std::env::var("SHIM_HISTORY_NODE")?,
                key("SHIM_HISTORY_CLUSTER_KEY_FILE")?,
                identity,
                std::env::var("SHIM_HISTORY_PEER_NODE").ok(),
                std::env::var("SHIM_HISTORY_PEER_URL").ok(),
                client(2)?,
                96 * 1024 * 1024 * 1024,
                match env("SHIM_HISTORY_PLACEMENT", "balanced").as_str() {
                    "local" => true,
                    "balanced" => false,
                    _ => return Err("invalid history placement".into()),
                },
            )
            .await?,
        )
    } else {
        None
    };
    let max_inflight = number("SHIM_MAX_INFLIGHT", 12000, 1, 1000000)?;
    let memory = number("SHIM_REQUEST_MEMORY_MIB", 4096, 64, 1048576)? * 1024 * 1024;
    let stream_memory = number("SHIM_STREAM_MEMORY_MIB", 4096, 64, 1048576)? * 1024 * 1024;
    let app = Arc::new(App {
        rules: arc_swap::ArcSwap::from_pointee(rules),
        client: client(10)?,
        media: media::Adapter::new(
            env("SHIM_MEDIA_ENABLE", "0") == "1",
            env("SHIM_MEDIA_ENABLE_VIDEO", "0") == "1",
            &env("SHIM_MEDIA_SOCKET", "/run/shim-media/jobs.sock"),
        )?,
        history: cluster,
        history_models: env("SHIM_HISTORY_MODELS", "*")
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
        tenant,
        key: binding_key,
        body_budget: Budget::new(memory),
        stream_budget: Budget::new(stream_memory),
        slots: Arc::new(Semaphore::new(max_inflight)),
        cpu: Arc::new(Semaphore::new(workers)),
        metrics: Arc::new(Metrics::default()),
        workers,
        max_inflight,
        rules_path: path,
        bandwidth: std::env::var("SHIM_MEDIA_LINK_BPS")
            .ok()
            .map(|s| s.parse::<u64>())
            .transpose()?
            .map(|rate| {
                assert!(rate >= 8000, "invalid SHIM_MEDIA_LINK_BPS");
                transport::bandwidth::Bandwidth::new(rate)
            }),
    });
    let reload = app.clone();
    tokio::spawn(async move {
        let mut previous = std::fs::metadata(&reload.rules_path)
            .and_then(|m| m.modified())
            .ok();
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let path = reload.rules_path.clone();
            let stamp = tokio::fs::metadata(&path)
                .await
                .and_then(|m| m.modified())
                .ok();
            if stamp == previous {
                continue;
            }
            previous = stamp;
            match tokio::task::spawn_blocking(move || load_rules(&path)).await {
                Ok(Ok(rules)) => {
                    reload.rules.store(Arc::new(rules));
                    eprintln!("rules reloaded and validated");
                }
                _ => eprintln!("rules reload rejected; retaining last valid snapshot"),
            }
        }
    });
    if let Some(cluster) = &app.history {
        let cluster = Arc::downgrade(cluster);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(cluster) = cluster.upgrade() else {
                    break;
                };
                let _ = cluster.local_call("cleanup", vec![]).await;
            }
        });
    }
    let host = env("SHIM_HOST", "0.0.0.0");
    let address: SocketAddr = format!("{host}:{}", number("SHIM_PORT", 8080, 1, 65535)?).parse()?;
    let socket = if address.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    socket.bind(address)?;
    let listener = socket.listen(number("SHIM_BACKLOG", 4096, 128, 65535)? as u32)?;
    let shutdown_seconds = number("SHIM_SHUTDOWN_SECONDS", 60, 1, 3600)? as u64;
    let (shutdown, mut changed) = tokio::sync::watch::channel(false);
    let mut public = tokio::spawn(
        axum::serve(
            transport::listener::LimitedListener::new(
                listener,
                number("SHIM_MAX_CONNECTIONS", 24000, 1, 1000000)?,
            ),
            transport::router(app.clone())
                .into_make_service_with_connect_info::<transport::listener::Peer>(),
        )
        .with_graceful_shutdown(async move {
            let _ = changed.changed().await;
        })
        .into_future(),
    );
    let peer_handle = axum_server::Handle::new();
    let mut peer_task = None;
    if let Ok(port) = std::env::var("SHIM_PEER_PORT") {
        if app.history.is_none() {
            return Err("peer listener requires history".into());
        }
        let address: SocketAddr = format!("{}:{port}", env("SHIM_PEER_HOST", &host)).parse()?;
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(
            std::env::var("SHIM_PEER_TLS_CERT")?,
            std::env::var("SHIM_PEER_TLS_KEY")?,
        )
        .await?;
        let handle = peer_handle.clone();
        let router = transport::peer_router(app.clone());
        let listener = std::net::TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        peer_task = Some(tokio::spawn(async move {
            axum_server::from_tcp_rustls(listener, tls)
                .handle(handle)
                .serve(router.into_make_service())
                .await
        }));
    }
    eprintln!(
        "Rust Shim ready address={address} threads={workers} max_inflight={max_inflight} commit={}",
        option_env!("SHIM_GIT_COMMIT").unwrap_or("development")
    );
    let signal = async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {_=tokio::signal::ctrl_c()=>(),_=term.recv()=>()}
    };
    let peer_ended = async {
        if let Some(peer) = &mut peer_task {
            Some(peer.await)
        } else {
            std::future::pending().await
        }
    };
    tokio::select! {_=signal=>(),result=&mut public=>{result??;return Err("public listener stopped".into())},_=peer_ended=>{public.abort();return Err("history peer listener stopped".into())}}
    let _ = shutdown.send(true);
    peer_handle.graceful_shutdown(Some(Duration::from_secs(shutdown_seconds)));
    if tokio::time::timeout(Duration::from_secs(shutdown_seconds), &mut public)
        .await
        .is_err()
    {
        public.abort();
    }
    if let Some(mut peer) = peer_task {
        if tokio::time::timeout(Duration::from_secs(shutdown_seconds), &mut peer)
            .await
            .is_err()
        {
            peer.abort();
        }
    }
    Ok(())
}
