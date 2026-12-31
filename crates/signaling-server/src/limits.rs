//! Connection limits: at most a configured number of open TCP connections per client address and in
//! all (HTTP and the WebSockets they upgrade to), so many new ones in a time (see `guard`), next to none
//! from a blocked address, and [`HEADER_READ_TIMEOUT`] to send a complete request, the WebSocket upgrade
//! included. A connection over them is closed before TLS, which is what costs the most.

use crate::guard::{Guard, Place};
use axum_server::accept::Accept;
use std::{
    collections::HashMap,
    future::{Ready, ready},
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};

/// Open connections allowed per client IP unless configured. A room has at most 5 viewers and
/// a host, but many people behind one carrier NAT (CGNAT) share an IP, hence the margin.
pub const DEFAULT_MAX_CONNECTIONS_PER_IP: usize = 30;
/// Open connections in all, unless configured: 30 rooms full use 180.
pub const DEFAULT_MAX_CONNECTIONS: usize = 1000;
/// Time to send a request's headers, the WebSocket upgrade included, after the connection (and
/// TLS) is accepted; also the most an idle keep-alive connection is kept.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Open {
    by_place: HashMap<Place, usize>,
    all: usize,
}

type Counts = Arc<Mutex<Open>>;

/// An acceptor that refuses a connection when its address already has `max` open ones, when there are
/// `max_all` in all, or when the guard says no.
#[derive(Clone)]
pub struct IpLimit {
    max: usize,
    max_all: usize,
    guard: Arc<Guard>,
    counts: Counts,
}

impl IpLimit {
    pub fn new(max: usize, max_all: usize, guard: Arc<Guard>) -> Self {
        Self {
            max,
            max_all,
            guard,
            counts: Arc::default(),
        }
    }

    /// Only the open connections of each address, for tests.
    #[cfg(test)]
    pub fn only(max: usize) -> Self {
        let guard = Guard::new(crate::guard::Limits::default(), Duration::ZERO);
        Self::new(max, DEFAULT_MAX_CONNECTIONS, Arc::new(guard))
    }

    /// Open connections of `ip`, for tests.
    #[cfg(test)]
    pub fn open(&self, ip: std::net::IpAddr) -> usize {
        self.counts
            .lock()
            .map_or(0, |c| c.by_place.get(&Place::of(ip)).copied().unwrap_or(0))
    }
}

impl<S> Accept<TcpStream, S> for IpLimit {
    type Stream = Counted;
    type Service = S;
    type Future = Ready<io::Result<(Counted, S)>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let ip = match stream.peer_addr() {
            Ok(addr) => addr.ip(),
            Err(e) => return ready(Err(e)),
        };
        let refuse = |why| ready(Err(io::Error::other(why)));
        let place = Place::of(ip);
        let blocked = self.guard.is_blocked(ip);
        let Ok(mut counts) = self.counts.lock() else {
            return refuse("connection counts lock poisoned");
        };
        let open = counts.by_place.get(&place).copied().unwrap_or(0);
        // One at a time and few of them, to be told that it is blocked
        if blocked && (open > 0 || !self.guard.may_be_told(ip)) {
            return refuse("blocked address");
        }
        if open >= self.max {
            return refuse("too many connections from this address");
        }
        if counts.all >= self.max_all {
            return refuse("too many connections");
        }
        // Last: what is refused above takes nothing from it
        if !self.guard.may_connect(ip) {
            return refuse("too many new connections from this address");
        }
        counts.by_place.insert(place, open + 1);
        counts.all += 1;
        drop(counts);
        set_tcp_keepalive(&stream);
        ready(Ok((
            Counted {
                inner: stream,
                place,
                counts: Arc::clone(&self.counts),
            },
            service,
        )))
    }
}

/// TCP keepalive on an accepted connection: probes after 60 s idle, every 10 s, 5 of them,
/// so a peer gone without a FIN is noticed in about 2 minutes even with nothing to send (the
/// WebSocket ping, see `keepalive`, notices sooner). A failure only loses the probes.
fn set_tcp_keepalive(stream: &TcpStream) {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(10))
        .with_retries(5);
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive);
}

/// An accepted connection; closing it frees its place.
pub struct Counted {
    inner: TcpStream,
    place: Place,
    counts: Counts,
}

impl Drop for Counted {
    fn drop(&mut self) {
        let Ok(mut counts) = self.counts.lock() else {
            return;
        };
        counts.all = counts.all.saturating_sub(1);
        if let Some(open) = counts.by_place.get_mut(&self.place) {
            *open = open.saturating_sub(1);
            if *open == 0 {
                counts.by_place.remove(&self.place);
            }
        }
    }
}

impl AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Counted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// The HTTP server on `listener` with these limits, plain HTTP.
pub fn plain_server(
    listener: std::net::TcpListener,
    limit: IpLimit,
    header_read_timeout: Duration,
) -> io::Result<axum_server::Server<std::net::SocketAddr, IpLimit>> {
    let mut server = axum_server::from_tcp(listener)?.acceptor(limit);
    server
        .http_builder()
        .http1()
        .header_read_timeout(header_read_timeout);
    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};
    use std::net::IpAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A server with `limit` and `timeout` on a free local port.
    fn start(limit: &IpLimit, timeout: Duration) -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/", get(|| async { "ok" }));
        let server = plain_server(listener, limit.clone(), timeout).unwrap();
        tokio::spawn(server.serve(app.into_make_service()));
        addr
    }

    /// Whether the server closes `stream` within `wait` (read returns 0 or an error).
    async fn closed_within(stream: &mut TcpStream, wait: Duration) -> bool {
        let mut buf = [0u8; 64];
        matches!(
            tokio::time::timeout(wait, stream.read(&mut buf)).await,
            Ok(Ok(0)) | Ok(Err(_))
        )
    }

    async fn wait_for_open(limit: &IpLimit, ip: IpAddr, n: usize) {
        for _ in 0..100 {
            if limit.open(ip) == n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("expected {n} open connections, have {}", limit.open(ip));
    }

    #[tokio::test]
    async fn test_connections_over_the_limit_are_refused_and_places_free_up() {
        let limit = IpLimit::only(3);
        let addr = start(&limit, Duration::from_secs(30));
        let ip = addr.ip();
        let mut open = Vec::new();
        for _ in 0..3 {
            open.push(TcpStream::connect(addr).await.unwrap());
        }
        wait_for_open(&limit, ip, 3).await;
        let mut fourth = TcpStream::connect(addr).await.unwrap();
        assert!(
            closed_within(&mut fourth, Duration::from_secs(2)).await,
            "over the limit"
        );
        assert_eq!(limit.open(ip), 3);

        // Closing one frees its place
        drop(open.pop());
        wait_for_open(&limit, ip, 2).await;
        let mut again = TcpStream::connect(addr).await.unwrap();
        again
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        again.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    #[tokio::test]
    async fn test_the_total_counts_every_address_and_frees_up() {
        let guard = Guard::new(crate::guard::Limits::default(), Duration::ZERO);
        let limit = IpLimit::new(3, 5, Arc::new(guard));
        let addr = start(&limit, Duration::from_secs(30));
        let connect = async |n: u8| {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind(([127, 0, 0, n], 0).into()).unwrap();
            socket.connect(addr).await.unwrap()
        };
        let mut open = Vec::new();
        for n in [2, 2, 2, 3, 3] {
            open.push(connect(n).await);
        }
        wait_for_open(&limit, [127, 0, 0, 3].into(), 2).await;
        let mut sixth = connect(4).await;
        assert!(closed_within(&mut sixth, Duration::from_secs(2)).await);
        drop(open.pop());
        wait_for_open(&limit, [127, 0, 0, 3].into(), 1).await;
        let _in = connect(4).await;
        wait_for_open(&limit, [127, 0, 0, 4].into(), 1).await;
    }

    #[tokio::test]
    async fn test_a_connection_that_sends_no_request_is_closed() {
        let limit = IpLimit::only(10);
        let addr = start(&limit, Duration::from_millis(300));
        let mut idle = TcpStream::connect(addr).await.unwrap();
        // A partial request line, then nothing
        idle.write_all(b"GET / HT").await.unwrap();
        assert!(closed_within(&mut idle, Duration::from_secs(3)).await);
        wait_for_open(&limit, addr.ip(), 0).await;
    }
    #[tokio::test]
    async fn test_accepted_sockets_get_tcp_keepalive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let sock = socket2::SockRef::from(&stream);
        assert!(!sock.keepalive().unwrap(), "off by default");
        set_tcp_keepalive(&stream);
        assert!(sock.keepalive().unwrap());
        assert_eq!(sock.tcp_keepalive_time().unwrap(), Duration::from_secs(60));
        assert_eq!(
            sock.tcp_keepalive_interval().unwrap(),
            Duration::from_secs(10)
        );
        assert_eq!(sock.tcp_keepalive_retries().unwrap(), 5);
    }
}
