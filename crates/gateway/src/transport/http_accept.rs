//! Keep plain HTTP acceptance independent of busy HTTP/SSE worker scheduling.
//!
//! There is no unbounded handoff queue: a connection permit covers the accepted
//! socket, its pending worker task, and its entire HTTP lifetime. Accepted sockets
//! are deregistered here and registered on the worker runtime, which owns all I/O.
use super::{
    listener::{Connection, Peer},
    metrics::Metrics,
};
use axum::{Router, body::Body, extract::ConnectInfo};
use hyper::{body::Incoming, service::service_fn};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
};
use std::{
    io,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, TcpStream},
    runtime::Handle,
    sync::{Semaphore, watch},
    task::JoinSet,
};
use tower_service::Service;

struct CancelOnDrop(watch::Sender<bool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

struct Pending(Arc<Metrics>);
impl Pending {
    fn new(metrics: Arc<Metrics>) -> Self {
        metrics.http_pending.fetch_add(1, Ordering::Relaxed);
        Self(metrics)
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.0.http_pending.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn closing(receiver: &mut watch::Receiver<bool>) {
    let _ = receiver.wait_for(|closing| *closing).await;
}

/// One lightweight accept runtime for all already-bound plain HTTP listeners.
/// The caller retains bind/locality checks; no socket is rebound or reused here.
pub async fn serve(
    listeners: Vec<(TcpListener, Router)>,
    slots: Arc<Semaphore>,
    metrics: Arc<Metrics>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    if listeners.is_empty() {
        return Err(io::Error::other("no HTTP listeners"));
    }
    let sockets = listeners
        .into_iter()
        .map(|(listener, router)| Ok((listener.into_std()?, router)))
        .collect::<io::Result<Vec<_>>>()?;
    let worker = Handle::current();
    let (done, result) = tokio::sync::oneshot::channel();
    let (cancel, mut cancelled) = watch::channel(false);
    let _cancel = CancelOnDrop(cancel);
    std::thread::Builder::new().name("shim-accept".into()).spawn(move || {
        let result = (|| {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            runtime.block_on(async move {
                let (stop, mut stopped) = watch::channel(false);
                let listeners = sockets.into_iter().map(|(socket, router)| {
                    Ok((TcpListener::from_std(socket)?, router))
                }).collect::<io::Result<Vec<_>>>()?;
                let mut tasks = JoinSet::new();
                for (listener, router) in listeners {
                    tasks.spawn(accept_loop(listener, router, slots.clone(), metrics.clone(), worker.clone(), stop.clone(), stopped.clone()));
                }
                let mut outcome = tokio::select! {
                    biased;
                    _ = closing(&mut shutdown) => Ok(()),
                    _ = closing(&mut cancelled) => Ok(()),
                    _ = closing(&mut stopped) => Err(io::Error::other("HTTP accept loop failed; draining connections")),
                    result = tasks.join_next() => match result {
                        Some(Ok(Err(error))) => Err(error),
                        Some(Err(error)) => Err(io::Error::other(error)),
                        _ => Err(io::Error::other("HTTP accept loop stopped")),
                    },
                };
                stop.send_replace(true);
                while let Some(result) = tasks.join_next().await {
                    if outcome.is_ok() {
                        outcome = result.map_err(io::Error::other).and_then(|result| result);
                    }
                }
                outcome
            })
        })();
        let _ = done.send(result);
    })?;
    result
        .await
        .map_err(|_| io::Error::other("HTTP accept thread stopped"))?
}

fn reap(result: Result<(), tokio::task::JoinError>, metrics: &Metrics) {
    if result.is_err() {
        metrics.http_task_failed.fetch_add(1, Ordering::Relaxed);
    }
}

async fn accept_loop(
    listener: TcpListener,
    router: Router,
    slots: Arc<Semaphore>,
    metrics: Arc<Metrics>,
    worker: Handle,
    stop: watch::Sender<bool>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let mut tasks = JoinSet::new();
    let mut outcome = Ok(());
    loop {
        tokio::select! {
            biased;
            _ = closing(&mut shutdown) => break,
            Some(result) = tasks.join_next() => reap(result, &metrics),
            accepted = listener.accept() => match accepted {
                Ok((stream, source)) => {
                    let accepted_at = Instant::now();
                    metrics.http_accepted.fetch_add(1, Ordering::Relaxed);
                    let Ok(permit) = slots.clone().try_acquire_owned() else {
                        metrics.http_rejected.fetch_add(1, Ordering::Relaxed);
                        continue;
                    };
                    // Never carry a socket registered on the accept reactor into
                    // the business runtime. It must remain nonblocking in transit.
                    let stream = match stream.into_std() {
                        Ok(stream) => stream,
                        Err(_) => { metrics.http_socket_failed.fetch_add(1, Ordering::Relaxed); continue; }
                    };
                    let router = router.clone();
                    let mut shutdown = shutdown.clone();
                    let metrics = metrics.clone();
                    let pending = Pending::new(metrics.clone());
                    tasks.spawn_on(async move {
                        drop(pending);
                        metrics.observe(7, accepted_at.elapsed());
                        if *shutdown.borrow() { return; }
                        let stream = match TcpStream::from_std(stream).and_then(|stream| {
                            stream.set_nodelay(true)?;
                            Ok(Connection::plain(stream, permit))
                        }) {
                            Ok(stream) => stream,
                            Err(_) => { metrics.http_socket_failed.fetch_add(1, Ordering::Relaxed); return; }
                        };
                        serve_connection(stream, source, router, &mut shutdown, accepted_at, metrics).await;
                    }, &worker);
                }
                Err(error) => {
                    let class = error_class(&error);
                    let count = metrics.http_accept_errors[class].fetch_add(1, Ordering::Relaxed) + 1;
                    if count.is_power_of_two() {
                        eprintln!("HTTP accept error class={class} errno={:?} count={count}", error.raw_os_error());
                    }
                    if class == 2 {
                        stop.send_replace(true);
                        outcome = Err(error);
                        break;
                    }
                    if class == 0 {
                        tokio::task::yield_now().await;
                    } else {
                        tokio::select! {
                            _ = closing(&mut shutdown) => break,
                            _ = tokio::time::sleep(Duration::from_millis(100)) => {},
                        }
                    }
                }
            }
        }
    }
    drop(listener);
    while let Some(result) = tasks.join_next().await {
        reap(result, &metrics);
    }
    outcome
}

// Linux can surface pending network errors from accept(2); retry them without
// the resource-exhaustion backoff. Invalid listening FDs fail the listener closed.
fn error_class(error: &io::Error) -> usize {
    #[cfg(target_os = "linux")]
    if error.raw_os_error() == Some(libc::ENONET) {
        return 0;
    }
    if matches!(
        error.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    ) || matches!(
        error.raw_os_error(),
        Some(
            libc::EPROTO
                | libc::ENETDOWN
                | libc::ENOPROTOOPT
                | libc::EHOSTDOWN
                | libc::EHOSTUNREACH
                | libc::EOPNOTSUPP
                | libc::ENETUNREACH
        )
    ) {
        0
    } else if matches!(
        error.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK)
    ) {
        2
    } else {
        1
    }
}

async fn serve_connection(
    stream: Connection,
    source: SocketAddr,
    router: Router,
    shutdown: &mut watch::Receiver<bool>,
    accepted_at: Instant,
    metrics: Arc<Metrics>,
) {
    let first = AtomicBool::new(true);
    let service = service_fn(move |mut request: http::Request<Incoming>| {
        if first.swap(false, Ordering::Relaxed) {
            metrics.observe(8, accepted_at.elapsed());
        }
        request.extensions_mut().insert(ConnectInfo(Peer(source)));
        router.clone().call(request.map(Body::new))
    });
    // Match axum::serve's HTTP/1, HTTP/2 and upgrade behavior.
    let mut builder = Builder::new(TokioExecutor::new());
    builder.http2().enable_connect_protocol();
    let connection = builder.serve_connection_with_upgrades(TokioIo::new(stream), service);
    tokio::pin!(connection);
    tokio::select! {
        _ = connection.as_mut() => {},
        _ = closing(shutdown) => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}
