//! The runner's transport connections: at most so many at once, each closed once it has gone without an attached
//! stream for a while, so connecting costs nothing that outlives an authenticated stream.

use std::{
    io,
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Sleep,
};
use tokio_stream::{Stream, StreamExt, wrappers::TcpListenerStream};
use tonic::transport::server::Connected;

/// The connections `listener` accepts, at most `limit` at once; one past it is closed at once.
pub(crate) fn incoming(
    listener: TcpListener,
    limit: usize,
    idle: Duration,
) -> impl Stream<Item = io::Result<Connection>> {
    let permits = Arc::new(Semaphore::new(limit));
    TcpListenerStream::new(listener).filter_map(move |accepted| {
        let io = match accepted {
            Ok(io) => io,
            Err(error) => return Some(Err(error)),
        };
        if let Err(error) = io.set_nodelay(true) {
            tracing::debug!(%error, "cannot disable Nagle's algorithm on a connection");
        }
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            tracing::debug!("too many connections; closing a new one");
            return None;
        };
        Some(Ok(Connection { io, link: Link::default(), idle, closing: None, expired: false, _permit: permit }))
    })
}

/// A connection's attached streams, which every request on it can reach.
#[derive(Clone, Default)]
pub(crate) struct Link(Arc<Shared>);

#[derive(Default)]
struct Shared {
    attached: AtomicUsize,
    /// Wakes the connection to start its idle timer once its last stream detaches.
    waker: Mutex<Option<Waker>>,
}

impl Link {
    /// Counts an authenticated stream until the returned guard drops.
    pub fn attach(&self) -> Attached {
        self.0.attached.fetch_add(1, Ordering::SeqCst);
        Attached(self.0.clone())
    }
}

/// One attached stream, which keeps its connection open.
pub(crate) struct Attached(Arc<Shared>);

impl Drop for Attached {
    fn drop(&mut self) {
        if self.0.attached.fetch_sub(1, Ordering::SeqCst) == 1 {
            let waker = self.0.waker.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

/// An accepted connection, holding one of the runner's connection slots.
pub(crate) struct Connection {
    io: TcpStream,
    link: Link,
    idle: Duration,
    /// Runs while no stream is attached.
    closing: Option<Pin<Box<Sleep>>>,
    /// `closing` fired, so every read and write fails from now on.
    expired: bool,
    _permit: OwnedSemaphorePermit,
}

impl Connection {
    /// Fails once the connection has gone `idle` without an attached stream. Reads, writes, flushes and shutdowns all
    /// check it and register the timer, so it fires however the connection is blocked, even on a peer that never reads.
    fn check(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if !self.expired {
            self.expired = self.went_idle(cx);
        }
        if self.expired { Err(io::Error::new(io::ErrorKind::TimedOut, "no stream attached")) } else { Ok(()) }
    }

    /// Whether the connection has gone `idle` without an attached stream.
    fn went_idle(&mut self, cx: &mut Context<'_>) -> bool {
        let shared = &self.link.0;
        {
            let mut waker = shared.waker.lock().unwrap_or_else(PoisonError::into_inner);
            if !waker.as_ref().is_some_and(|waker| waker.will_wake(cx.waker())) {
                *waker = Some(cx.waker().clone());
            }
        }
        if shared.attached.load(Ordering::SeqCst) > 0 {
            self.closing = None;
            return false;
        }
        let idle = self.idle;
        let closing = self.closing.get_or_insert_with(|| Box::pin(tokio::time::sleep(idle)));
        closing.as_mut().poll(cx).is_ready()
    }
}

impl Connected for Connection {
    type ConnectInfo = Link;

    fn connect_info(&self) -> Link {
        self.link.clone()
    }
}

impl AsyncRead for Connection {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if let Err(error) = self.check(cx) {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if let Err(error) = self.check(cx) {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if let Err(error) = self.check(cx) {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Err(error) = self.check(cx) {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Err(error) = self.check(cx) {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}
