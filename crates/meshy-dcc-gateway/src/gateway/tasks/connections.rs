//! Connections the gateway listeners accepted, closable from the supervisor.
//!
//! `axum::serve` runs every accepted connection on a task of its own. A yield
//! stops the accept loop and lets requests finish, but nothing outside those
//! tasks can end them: an open `GET /mcp` stream would outlive the drain
//! window on a runtime that keeps going (a gateway embedded in a host), keep
//! its client from reconnecting, and keep the port from a successor's
//! exclusive bind. Each accepted stream here fails its reads and writes once
//! the supervisor closes the connections, so its task ends and its socket is
//! released.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::serve::{Listener, ListenerExt, TapIo};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use super::GatewayTaskGroup;

/// The supervisor's side. Dropping it closes the connections too, so an
/// aborted supervisor does not leave them running.
pub(crate) struct Connections {
    close: CancellationToken,
    open: Option<mpsc::Sender<()>>,
    released: mpsc::Receiver<()>,
}

/// A gateway listener whose connections [`Connections`] can close.
///
/// The no-op `tap_io` keeps `ConnectInfo<SocketAddr>` working: axum provides
/// it for `TcpListener` and for `TapIo` over any listener.
pub(crate) type GatewayListener = TapIo<ClosableListener, fn(&mut ClosableStream)>;

impl Connections {
    pub(crate) fn new() -> Self {
        // Every listener and stream holds a sender; the channel closes once
        // they are all gone.
        let (open, released) = mpsc::channel(1);
        Self {
            close: CancellationToken::new(),
            open: Some(open),
            released,
        }
    }

    pub(crate) fn listener(&self, inner: TcpListener) -> GatewayListener {
        let open = self
            .open
            .clone()
            .expect("listeners are made before closing");
        ClosableListener {
            inner,
            close: self.close.clone(),
            open,
        }
        .tap_io(no_tap as fn(&mut ClosableStream))
    }

    /// Close every accepted connection, stop the `listeners`, and wait at
    /// most `bound` until the listeners and every connection they accepted
    /// have released their sockets.
    pub(super) async fn close_all(mut self, listeners: GatewayTaskGroup, bound: Duration) -> bool {
        self.close.cancel();
        // A listener still accepting holds its socket until it is stopped.
        drop(listeners);
        self.open = None;
        tokio::time::timeout(bound, self.released.recv())
            .await
            .is_ok()
    }
}

fn no_tap(_: &mut ClosableStream) {}

impl Drop for Connections {
    fn drop(&mut self) {
        self.close.cancel();
    }
}

pub(crate) struct ClosableListener {
    // Dropped before `open`, so the socket is closed once the channel sees it go.
    inner: TcpListener,
    close: CancellationToken,
    open: mpsc::Sender<()>,
}

impl Listener for ClosableListener {
    type Io = ClosableStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, addr) = Listener::accept(&mut self.inner).await;
        let stream = ClosableStream {
            io,
            close: self.close.clone(),
            read_closed: Box::pin(self.close.clone().cancelled_owned()),
            write_closed: Box::pin(self.close.clone().cancelled_owned()),
            reset: false,
            _open: self.open.clone(),
        };
        (stream, addr)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Listener::local_addr(&self.inner)
    }
}

pub(crate) struct ClosableStream {
    // Dropped before `_open`, so the socket is closed once the channel sees it go.
    io: TcpStream,
    close: CancellationToken,
    // One wait per direction: a split stream reads and writes on two tasks,
    // and a wait wakes only the task that polled it last.
    read_closed: Pin<Box<WaitForCancellationFutureOwned>>,
    write_closed: Pin<Box<WaitForCancellationFutureOwned>>,
    reset: bool,
    _open: mpsc::Sender<()>,
}

#[derive(Clone, Copy)]
enum Side {
    Read,
    Write,
}

impl ClosableStream {
    /// Run a read or write unless the supervisor closed the connections.
    /// One that would wait also waits for the close, so a connection idle on
    /// its client wakes when that happens.
    fn guard<T>(
        &mut self,
        side: Side,
        cx: &mut Context<'_>,
        op: impl FnOnce(Pin<&mut TcpStream>, &mut Context<'_>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if self.close.is_cancelled() {
            return Poll::Ready(Err(self.abort()));
        }
        let poll = op(Pin::new(&mut self.io), cx);
        let closed = match side {
            Side::Read => &mut self.read_closed,
            Side::Write => &mut self.write_closed,
        };
        if poll.is_pending() && closed.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(self.abort()));
        }
        poll
    }

    fn abort(&mut self) -> io::Error {
        if !self.reset {
            self.reset = true;
            // End with a reset, not a FIN: a server-side close leaves the
            // port in TIME_WAIT, which blocks a successor's exclusive bind.
            let _ = socket2::SockRef::from(&self.io).set_linger(Some(Duration::ZERO));
        }
        io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "the gateway closed the connection",
        )
    }
}

impl AsyncRead for ClosableStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut()
            .guard(Side::Read, cx, |io, cx| io.poll_read(cx, buf))
    }
}

// Flush and shutdown pass through: a connection that has written its whole
// response finishes normally instead of being reset.
impl AsyncWrite for ClosableStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut()
            .guard(Side::Write, cx, |io, cx| io.poll_write(cx, buf))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.get_mut()
            .guard(Side::Write, cx, |io, cx| io.poll_write_vectored(cx, bufs))
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

#[cfg(test)]
#[path = "connections_tests.rs"]
mod tests;
