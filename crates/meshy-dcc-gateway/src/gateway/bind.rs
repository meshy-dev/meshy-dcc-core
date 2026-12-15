/// Attempt to bind `host:port` as an exclusive listener.
///
/// On Unix a bind to a specific address (the gateway's loopback port) turns
/// `SO_REUSEADDR` on and keeps `SO_REUSEPORT` off. That lets a new gateway
/// bind while connections the previous one closed are still in TIME_WAIT
/// (30 s on macOS), and two live listeners on the same address still exclude
/// each other, so the election keeps its first-bind-wins rule. A wildcard
/// bind stays exclusive: with `SO_REUSEADDR` macOS would let it overlap a
/// listener on any single address, which no probe can rule out. On Windows
/// `SO_REUSEADDR` would let a second process take over a live port, so it
/// stays off there.
///
/// Returns a bound listener on success, or a detailed `io::Error` on failure.
/// Used by both the initial gateway competition and the challenger retry loop.
///
/// Unlike earlier revisions that returned `Option<TcpListener>` via `.ok()?`,
/// this surface preserves the real cause — `EADDRINUSE`, `EACCES`, a Windows
/// overlapped-I/O registration error from `TcpListener::from_std`, etc. —
/// so callers can log it and distinguish "port in use" from "socket setup
/// failed" (issue #303, suggestion D).
pub(crate) async fn try_bind_port(
    host: &str,
    port: u16,
) -> std::io::Result<tokio::net::TcpListener> {
    use socket2::{Domain, Socket, Type};

    let addr: std::net::SocketAddr =
        format!("{host}:{port}")
            .parse()
            .map_err(|e: std::net::AddrParseError| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string())
            })?;
    let reuse_address = cfg!(unix) && !addr.ip().is_unspecified();
    if reuse_address && port != 0 && port_has_listener(addr).await {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            format!("another listener accepts connections on port {port}"),
        ));
    }
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    socket.set_reuse_address(reuse_address)?;
    #[cfg(unix)]
    socket.set_reuse_port(false)?;
    socket.bind(&addr.into())?;
    socket.listen(128)?;
    socket.set_nonblocking(true)?;
    tokio::net::TcpListener::from_std(std::net::TcpListener::from(socket))
}

/// Whether something already accepts connections on `addr`, a specific
/// address.
///
/// On BSD-derived systems such as macOS, `SO_REUSEADDR` also lets a bind to
/// one address succeed while another socket listens on the wildcard address
/// for the same port. A listener reachable at `addr` must still win, so the
/// bind first tries to connect to it. Only leftovers in TIME_WAIT refuse that
/// connection and let the bind go ahead.
async fn port_has_listener(addr: std::net::SocketAddr) -> bool {
    matches!(
        tokio::time::timeout(
            std::time::Duration::from_millis(250),
            tokio::net::TcpStream::connect(addr),
        )
        .await,
        Ok(Ok(_))
    )
}

/// `Option`-returning wrapper kept for the call sites that only care about
/// win/lose semantics. Non-`AddrInUse` errors are still logged so they are
/// never silently discarded (fixes the "silent bind error" leg of #303).
pub(crate) async fn try_bind_port_opt(host: &str, port: u16) -> Option<tokio::net::TcpListener> {
    match try_bind_port(host, port).await {
        Ok(l) => Some(l),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => None,
        Err(e) => {
            tracing::warn!(
                host = %host,
                port = port,
                error = %e,
                kind = ?e.kind(),
                "gateway bind failed (non-AddrInUse) — treating as lost election"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::try_bind_port;

    #[tokio::test]
    async fn a_live_listener_still_excludes_a_second_bind() {
        let first = try_bind_port("127.0.0.1", 0).await.unwrap();
        let port = first.local_addr().unwrap().port();

        let err = try_bind_port("127.0.0.1", port).await.unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    }

    /// With `SO_REUSEADDR`, macOS would let a bind to the loopback address
    /// share a port with a wildcard listener. The gateway must still lose.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_wildcard_listener_excludes_a_loopback_bind() {
        // std sets SO_REUSEADDR on Unix listeners, like the gateway does.
        let wildcard = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = wildcard.local_addr().unwrap().port();

        let err = try_bind_port("127.0.0.1", port).await.unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    }

    /// A wildcard bind must not overlap a listener on a single address, so it
    /// never uses `SO_REUSEADDR`; a loopback bind does, to skip TIME_WAIT.
    #[tokio::test]
    async fn only_specific_address_binds_reuse_the_address() {
        let wildcard = try_bind_port("0.0.0.0", 0).await.unwrap();
        let loopback = try_bind_port("127.0.0.1", 0).await.unwrap();

        assert!(!socket2::SockRef::from(&wildcard).reuse_address().unwrap());
        assert_eq!(
            socket2::SockRef::from(&loopback).reuse_address().unwrap(),
            cfg!(unix)
        );
    }

    /// The gateway closes connections itself when it yields, which leaves them
    /// in TIME_WAIT on its port. A successor must not wait that out.
    #[cfg(unix)]
    #[tokio::test]
    async fn rebinds_while_server_closed_connections_are_in_time_wait() {
        use tokio::io::AsyncReadExt;

        let listener = try_bind_port("127.0.0.1", 0).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        // The server side closes first, so its end enters TIME_WAIT.
        drop(accepted);
        let mut buf = [0_u8; 1];
        assert_eq!(client.read(&mut buf).await.unwrap(), 0);
        drop(client);
        drop(listener);

        let rebound = try_bind_port("127.0.0.1", port).await;

        assert!(rebound.is_ok(), "rebind failed: {:?}", rebound.err());
    }
}
