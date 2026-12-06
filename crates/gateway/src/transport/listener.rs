//! Bound accepted sockets independently of active inference requests.
use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore},
};
pub struct LimitedListener {
    inner: TcpListener,
    slots: Arc<Semaphore>,
}
pub struct Connection {
    inner: TcpStream,
    _permit: OwnedSemaphorePermit,
    _source: Option<SourcePermit>,
}
#[derive(Clone, Copy)]
pub struct Peer(pub SocketAddr);
impl LimitedListener {
    pub fn new(inner: TcpListener, max: usize) -> Self {
        Self::shared(inner, Arc::new(Semaphore::new(max)))
    }
    pub fn shared(inner: TcpListener, slots: Arc<Semaphore>) -> Self {
        Self { inner, slots }
    }
}
impl axum::serve::Listener for LimitedListener {
    type Io = Connection;
    type Addr = SocketAddr;
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, addr)) => {
                    if let Ok(permit) = self.slots.clone().try_acquire_owned() {
                        let _ = stream.set_nodelay(true);
                        return (
                            Connection {
                                inner: stream,
                                _permit: permit,
                                _source: None,
                            },
                            addr,
                        );
                    }
                    drop(stream);
                    tokio::task::yield_now().await;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            }
        }
    }
    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}
impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, LimitedListener>>
    for Peer
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, LimitedListener>) -> Self {
        Self(*stream.remote_addr())
    }
}
impl AsyncRead for Connection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buffer)
    }
}
impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buffer)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, buffers)
    }
}

impl axum::extract::connect_info::Connected<SocketAddr> for Peer {
    fn connect_info(address: SocketAddr) -> Self {
        Self(address)
    }
}

type Sources = Arc<std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>>>;
struct SourcePermit {
    source: std::net::IpAddr,
    counts: Sources,
}
impl Drop for SourcePermit {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().unwrap();
        if let Some(count) = counts.get_mut(&self.source) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.source);
            }
        }
    }
}
#[derive(Clone)]
pub struct TlsLimit {
    slots: Arc<Semaphore>,
    counts: Sources,
    per_ip: usize,
}
impl TlsLimit {
    pub fn new(max: usize, per_ip: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(max)),
            counts: Sources::default(),
            per_ip,
        }
    }
}
impl<S> axum_server::accept::Accept<TcpStream, S> for TlsLimit {
    type Stream = Connection;
    type Service = S;
    type Future = std::future::Ready<io::Result<(Self::Stream, S)>>;
    fn accept(&self, inner: TcpStream, service: S) -> Self::Future {
        std::future::ready((|| {
            let denied = || io::Error::other("TLS connection limit");
            let permit = self
                .slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| denied())?;
            let source = inner.peer_addr()?.ip().to_canonical();
            inner.set_nodelay(true)?;
            let mut counts = self.counts.lock().unwrap();
            let count = counts.entry(source).or_default();
            if *count >= self.per_ip {
                return Err(denied());
            }
            *count += 1;
            Ok((
                Connection {
                    inner,
                    _permit: permit,
                    _source: Some(SourcePermit {
                        source,
                        counts: self.counts.clone(),
                    }),
                },
                service,
            ))
        })())
    }
}
