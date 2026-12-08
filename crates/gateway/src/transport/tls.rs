//! Public TLS connection policy. Request, upstream and SSE deadlines live in transport.
use super::listener::{Peer, TlsAdmissionError, TlsLimit};
use axum::{Router, body::Body, extract::ConnectInfo};
use axum_server::tls_rustls::RustlsConfig;
use hyper::{
    body::Incoming,
    rt::{Sleep, Timer},
    server::conn::{http1, http2},
    service::service_fn,
};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use std::{
    io::{self, Write},
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
    task::{JoinError, JoinSet},
};
use tokio_rustls::TlsAcceptor;
use tower_service::Service;

#[derive(Clone, Copy)]
pub struct Timeouts {
    pub handshake: Duration,
    pub first_request: Option<Duration>,
    pub keepalive: Duration,
}

// Hyper starts this timer only while parsing a request head; after the first
// complete head, its next header timer starts once the HTTP/1 connection is
// reusable. There is no timer around a request handler or a streaming body.
struct HeaderTimer {
    first: AtomicBool,
    timeouts: Timeouts,
}

impl Timer for HeaderTimer {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Sleep>> {
        TokioTimer::default().sleep(duration)
    }

    fn sleep_until(&self, deadline: Instant) -> Pin<Box<dyn Sleep>> {
        if self.first.swap(false, Ordering::Relaxed) {
            // Hyper needs a Sleep even when only the initial deadline is
            // disabled. Tokio saturates an out-of-range sleep to its far future.
            self.sleep(self.timeouts.first_request.unwrap_or(Duration::MAX))
        } else {
            TokioTimer::default().sleep_until(deadline)
        }
    }
}

async fn closing(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|value| *value).await;
}

fn reap_connection(result: Result<(), JoinError>) {
    if let Err(error) = result {
        let reason = if error.is_panic() {
            "panicked"
        } else {
            "was cancelled"
        };
        let _ = writeln!(
            io::stderr().lock(),
            "public TLS connection task {} {reason}; continuing",
            error.id()
        );
    }
}

/// Counts public accept loops; already admitted requests can outlive these loops.
#[derive(Clone, Default)]
pub struct ListenerCount(Arc<Lifecycle>);

#[derive(Default)]
struct Lifecycle {
    accepting: AtomicUsize,
    established: AtomicUsize,
    first_timeouts: AtomicU64,
    rejected_global: AtomicU64,
    rejected_per_ip: AtomicU64,
}

impl ListenerCount {
    pub fn all_up(&self, expected: usize) -> bool {
        expected != 0 && self.0.accepting.load(Ordering::Acquire) == expected
    }

    pub fn established(&self) -> usize {
        self.0.established.load(Ordering::Acquire)
    }

    pub fn first_request_timeouts(&self) -> u64 {
        self.0.first_timeouts.load(Ordering::Relaxed)
    }
    pub fn admission_rejections(&self) -> [u64; 2] {
        [
            self.0.rejected_global.load(Ordering::Relaxed),
            self.0.rejected_per_ip.load(Ordering::Relaxed),
        ]
    }
    fn enter(&self) -> Live<'_> {
        Live::enter(&self.0.accepting)
    }
}

struct Live<'a>(&'a AtomicUsize);
impl<'a> Live<'a> {
    fn enter(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::Release);
        Self(count)
    }
}

impl Drop for Live<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

pub async fn serve(
    socket: std::net::TcpListener,
    tls: RustlsConfig,
    limits: TlsLimit,
    timeouts: Timeouts,
    router: Router,
    mut shutdown: watch::Receiver<bool>,
    listening: ListenerCount,
) -> io::Result<()> {
    socket.set_nonblocking(true)?;
    let listener = TcpListener::from_std(socket)?;
    let mut tasks = JoinSet::new();
    let accepting = listening.enter();
    loop {
        tokio::select! {
            biased;
            _ = closing(&mut shutdown) => break,
            Some(result) = tasks.join_next() => reap_connection(result),
            accepted = listener.accept() => match accepted {
                Ok((stream, source)) => {
                    // Keep the existing bound on live sockets, including handshakes.
                    let stream = match limits.admit(stream,source) {
                        Ok(s)=>s,
                        Err(TlsAdmissionError::Global)=>{listening.0.rejected_global.fetch_add(1, Ordering::Relaxed);continue},
                        Err(TlsAdmissionError::PerIp)=>{listening.0.rejected_per_ip.fetch_add(1, Ordering::Relaxed);continue},
                        Err(TlsAdmissionError::Socket)=>continue,
                    };
                    {
                        let tls = TlsAcceptor::from(tls.get_inner());
                        let router = router.clone();
                        let mut shutdown = shutdown.clone();
                        let lifecycle = listening.clone();
                        tasks.spawn(async move {
                            let stream = tokio::select! {
                                biased;
                                _ = closing(&mut shutdown) => return,
                                result = tokio::time::timeout(timeouts.handshake, tls.accept(stream)) => match result {
                                    Ok(Ok(stream)) => stream,
                                    _ => return,
                                },
                            };
                            let _open = Live::enter(&lifecycle.0.established);
                            serve_connection(TokioIo::new(stream), source, router, timeouts, shutdown, &lifecycle.0.first_timeouts).await;
                        });
                    }
                }
                Err(_) => tokio::select! {
                    _ = closing(&mut shutdown) => break,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {},
                },
            },
        }
    }
    drop(accepting);
    drop(listener);
    while let Some(result) = tasks.join_next().await {
        reap_connection(result);
    }
    Ok(())
}

async fn serve_connection(
    io: TokioIo<tokio_rustls::server::TlsStream<super::listener::Connection>>,
    source: SocketAddr,
    router: Router,
    timeouts: Timeouts,
    mut shutdown: watch::Receiver<bool>,
    first_timeouts: &AtomicU64,
) {
    let h2 = io.inner().get_ref().1.alpn_protocol() == Some(b"h2");
    let (first, mut first_seen) = oneshot::channel();
    let first = std::sync::Mutex::new(Some(first));
    let service = service_fn(move |mut request: http::Request<Incoming>| {
        if let Some(signal) = first.lock().unwrap().take() {
            let _ = signal.send(());
        }
        request.extensions_mut().insert(ConnectInfo(Peer(source)));
        router.clone().call(request.map(Body::new))
    });
    if h2 {
        // The old Python listener was HTTP/1.1. Preserve negotiated HTTP/2 and
        // don't use HTTP/1 keepalive deadlines on multiplexed streams.
        let connection = http2::Builder::new(TokioExecutor::new()).serve_connection(io, service);
        tokio::pin!(connection);
        let admitted = async {
            match timeouts.first_request {
                Some(limit) => match tokio::time::timeout(limit, first_seen).await {
                    Ok(result) => result.is_ok(),
                    Err(_) => {
                        first_timeouts.fetch_add(1, Ordering::Relaxed);
                        false
                    }
                },
                None => first_seen.await.is_ok(),
            }
        };
        tokio::select! {
            biased;
            // If an HTTP/2 request raced with shutdown, let it drain. A peer
            // still waiting to start HTTP/2 doesn't get to hold shutdown open.
            ok = admitted => if !ok { return; },
            _ = closing(&mut shutdown) => return,
            _ = &mut connection => return,
        }
        tokio::select! {
            biased;
            _ = closing(&mut shutdown) => {
                connection.as_mut().graceful_shutdown();
                // No exposed signal proves both stream completion and that all
                // pending writes are flushed. Keep driving the GOAWAY/PING
                // exchange even if an unresponsive peer can hold it open.
                tokio::select! {
                    biased;
                    _ = connection.as_mut() => {},
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {
                        let _ = writeln!(io::stderr().lock(), "public TLS HTTP/2 drain: still waiting for streams, pending writes or peer GOAWAY handshake");
                        let _ = connection.await;
                    },
                }
            },
            _ = &mut connection => {},
        }
    } else {
        let mut builder = http1::Builder::new();
        builder.timer(HeaderTimer {
            first: AtomicBool::new(true),
            timeouts,
        });
        // Use the keepalive window for subsequent heads. The per-connection
        // timer substitutes the first-request deadline only on the first head.
        builder.header_read_timeout(timeouts.keepalive);
        let connection = builder.serve_connection(io, service);
        tokio::pin!(connection);
        tokio::select! {
            biased;
            _ = closing(&mut shutdown) => {
                // The service is called synchronously during a poll of this
                // connection. Check the signal after observing shutdown, so
                // a request already delivered by that poll is never dropped.
                if first_seen.try_recv().is_ok() {
                    connection.as_mut().graceful_shutdown();
                    let _ = connection.await;
                }
            },
            result = &mut connection => {
                if result.is_err_and(|e|e.is_timeout()) && timeouts.first_request.is_some() && first_seen.try_recv().is_err(){first_timeouts.fetch_add(1,Ordering::Relaxed);}
            },
        }
    }
}
