//! Closing the connections the gateway listeners accepted.

use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Wake, Waker};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A listener of `connections` and a client connected to it, with the
/// stream the listener accepted for that client.
async fn accept_one(connections: &Connections) -> (GatewayListener, ClosableStream, TcpStream) {
    let mut listener = connections.listener(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (stream, _) = listener.accept().await;
    (listener, stream, client)
}

fn assert_aborted<T: std::fmt::Debug>(result: io::Result<T>) {
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
}

/// A stream with data waiting still fails once the connections are closed,
/// so a client that keeps sending cannot hold its connection open.
#[tokio::test]
async fn a_closed_stream_fails_reads_with_data_waiting() {
    let connections = Connections::new();
    let (_listener, mut stream, mut client) = accept_one(&connections).await;
    client.write_all(b"request").await.unwrap();
    let mut first_byte = [0];
    assert_eq!(stream.io.peek(&mut first_byte).await.unwrap(), 1);
    assert_eq!(first_byte, *b"r");

    connections.close.cancel();
    assert_aborted(stream.read(&mut [0u8; 16]).await);
}

/// The supervisor's side going away, as when its task is aborted, closes
/// the connections too.
#[tokio::test]
async fn dropping_the_connections_closes_what_they_accepted() {
    let connections = Connections::new();
    let (_listener, mut stream, _client) = accept_one(&connections).await;
    let (woken, waker) = wake_flag();
    let mut buf = [0; 16];
    let read = Pin::new(&mut stream).poll_read(
        &mut Context::from_waker(&waker),
        &mut ReadBuf::new(&mut buf),
    );
    assert!(read.is_pending(), "the client has sent nothing");

    drop(connections);
    assert!(woken.0.load(Ordering::SeqCst), "the idle read must wake");
    assert_aborted(stream.read(&mut buf).await);
}

/// Records whether it was woken.
struct WakeFlag(AtomicBool);

impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn wake_flag() -> (Arc<WakeFlag>, Waker) {
    let flag = Arc::new(WakeFlag(AtomicBool::new(false)));
    (flag.clone(), Waker::from(flag))
}

/// A WebSocket handler splits its stream into a reading and a writing task.
/// Closing wakes both, also when the writer, blocked on a client that does
/// not read, polled after the reader.
#[tokio::test]
async fn closing_wakes_both_halves_of_a_split_stream() {
    let connections = Connections::new();
    let (_listener, stream, _client) = accept_one(&connections).await;
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (read_woken, read_waker) = wake_flag();
    let (write_woken, write_waker) = wake_flag();

    let mut buf = [0u8; 16];
    let read = Pin::new(&mut reader).poll_read(
        &mut Context::from_waker(&read_waker),
        &mut ReadBuf::new(&mut buf),
    );
    assert!(read.is_pending(), "the client has sent nothing");
    let chunk = [0u8; 64 * 1024];
    let mut write_cx = Context::from_waker(&write_waker);
    while let Poll::Ready(written) = Pin::new(&mut writer).poll_write(&mut write_cx, &chunk) {
        written.expect("the client's buffers are not full yet");
    }

    connections.close.cancel();
    assert!(
        read_woken.0.load(Ordering::SeqCst),
        "the reading half must wake"
    );
    assert!(
        write_woken.0.load(Ordering::SeqCst),
        "the writing half must wake"
    );
    assert_aborted(reader.read(&mut buf).await);
    assert_aborted(writer.write(&chunk).await);
}

/// Closing stops a listener that is still accepting before it waits for the
/// sockets; a running listener would hold its socket for the whole bound.
#[tokio::test]
async fn closing_stops_listeners_that_still_accept() {
    let connections = Connections::new();
    let listener = connections.listener(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let accepting = tokio::spawn(async move {
        let _listener = listener;
        std::future::pending::<()>().await;
    });

    assert!(
        connections
            .close_all(
                GatewayTaskGroup::new(vec![accepting]),
                Duration::from_secs(1)
            )
            .await,
        "the listener must release its socket"
    );
}
