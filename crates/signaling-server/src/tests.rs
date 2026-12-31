//! The whole server, on a free local port, with clients of several addresses: all of 127.0.0.0/8 is
//! this machine.

use super::*;
use admin::Admin;
use axum::http::header::{AUTHORIZATION, ORIGIN};
use common::{
    CreateRoomResponse, HostToServer, Refusal, Refused, ServerToHost, SignalMessage, ViewerId,
    secret::Secret,
};
use futures_util::{SinkExt, StreamExt};
use guard::Limits;
use std::net::IpAddr;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, TcpStream, UnixStream},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{self, Message, client::IntoClientRequest},
};

const SECRET: &str = "test-room-secret-0123456789abcdefghij";
type Socket = WebSocketStream<TcpStream>;

struct Server {
    addr: SocketAddr,
    admin: Admin,
    handle: Handle,
    shutdown: Shutdown,
}

fn new_guard(limits: Limits) -> Arc<Guard> {
    Arc::new(Guard::new(limits, Duration::from_secs(3600)))
}

fn start(guard: Arc<Guard>) -> Server {
    start_with(guard, Relay::none())
}

fn start_with(guard: Arc<Guard>, relay: Relay) -> Server {
    let entry = Arc::new(Entry {
        secret: Secret::new(SECRET.to_owned()).unwrap(),
        open: false,
        min_version: None,
    });
    start_for(entry, guard, relay)
}

fn start_for(entry: Arc<Entry>, guard: Arc<Guard>, relay: Relay) -> Server {
    let relay = Arc::new(relay);
    let state: SharedState = Arc::new(Mutex::new(AllRooms(HashMap::new())));
    let shutdown = Shutdown::new();
    let app = routes(Arc::clone(&guard), entry, Arc::clone(&relay), &shutdown);
    let app = app.with_state(Arc::clone(&state));
    let listener = listen("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = listener.local_addr().unwrap();
    let limit = limits::IpLimit::new(
        limits::DEFAULT_MAX_CONNECTIONS_PER_IP,
        limits::DEFAULT_MAX_CONNECTIONS,
        Arc::clone(&guard),
    );
    let handle = Handle::new();
    let server = limits::plain_server(listener, limit, limits::HEADER_READ_TIMEOUT).unwrap();
    let server = server.handle(handle.clone());
    tokio::spawn(server.serve(app.into_make_service_with_connect_info::<SocketAddr>()));
    Server {
        addr,
        admin: Admin {
            state,
            guard,
            relay,
        },
        handle,
        shutdown,
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.handle.shutdown();
    }
}

fn client(n: u8) -> IpAddr {
    IpAddr::from([127, 0, 0, n])
}

impl Server {
    async fn connect(&self, from: IpAddr) -> TcpStream {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind((from, 0).into()).unwrap();
        socket.connect(self.addr).await.unwrap()
    }

    /// The status of an answer, or None if the connection was closed without one.
    async fn ask(&self, from: IpAddr, method: &str, path: &str, headers: &str) -> Option<String> {
        let mut stream = self.connect(from).await;
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n{headers}\r\n",
            self.addr
        );
        let _ = stream.write_all(request.as_bytes()).await;
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        (!answer.is_empty()).then(|| String::from_utf8_lossy(&answer).into_owned())
    }

    async fn status(&self, from: IpAddr, path: &str, headers: &str) -> u16 {
        status(self.ask(from, "GET", path, headers).await)
    }

    async fn make(&self, from: IpAddr) -> Result<CreateRoomResponse, u16> {
        self.make_with(from, "").await
    }

    async fn make_with(&self, from: IpAddr, more: &str) -> Result<CreateRoomResponse, u16> {
        let auth = format!("Authorization: Bearer {SECRET}\r\n{more}");
        let answer = self.ask(from, "POST", "/rooms", &auth).await;
        let body = answer.as_deref().and_then(|a| a.split_once("\r\n\r\n"));
        let made = body.and_then(|(_, body)| serde_json::from_str(body).ok());
        made.ok_or_else(|| status(answer))
    }

    async fn socket(&self, from: IpAddr, path: &str, token: &str) -> Result<Socket, u16> {
        let stream = self.connect(from).await;
        let mut request = format!("ws://{}{path}", self.addr)
            .into_client_request()
            .unwrap();
        let headers = request.headers_mut();
        headers.insert(ORIGIN, format!("http://{}", self.addr).parse().unwrap());
        headers.insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        match tokio_tungstenite::client_async(request, stream).await {
            Ok((socket, _)) => Ok(socket),
            Err(tungstenite::Error::Http(answer)) => Err(answer.status().as_u16()),
            Err(_) => Err(0),
        }
    }

    async fn host(&self, from: IpAddr, room: &CreateRoomResponse) -> Result<Socket, u16> {
        let path = format!("/ws/host/{}", room.room_id);
        self.socket(from, &path, &room.host_token).await
    }

    async fn viewer(
        &self,
        from: IpAddr,
        room: &CreateRoomResponse,
        q: &str,
    ) -> Result<Socket, u16> {
        let path = format!("/ws/viewer/{}{q}", room.room_id);
        self.socket(from, &path, "").await
    }

    fn order(&self, line: &str) -> Result<String, String> {
        let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
        self.admin.give(&args)
    }

    fn numbers(&self) -> Vec<u32> {
        let rooms = self.admin.state.lock().unwrap();
        rooms.0.values().map(|room| room.number).collect()
    }
}

/// 0 when the connection was closed without an answer.
fn status(answer: Option<String>) -> u16 {
    answer.map_or(0, |a| a.split(' ').nth(1).unwrap().parse().unwrap())
}

/// How the server closes a WebSocket.
async fn closed(socket: &mut Socket) -> Option<(u16, String)> {
    let end = async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Close(frame))) => {
                    return frame.map(|f| (u16::from(f.code), f.reason.to_string()));
                }
                Some(Ok(_)) => {}
                _ => return None,
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(3), end)
        .await
        .expect("still open")
}

fn ended() -> Option<(u16, String)> {
    let (code, reason) = common::CLOSE_ENDED;
    Some((code, reason.to_owned()))
}

/// The host's next message.
async fn heard(host: &mut Socket) -> ServerToHost {
    let next = async {
        loop {
            match host.next().await {
                Some(Ok(Message::Text(text))) => return serde_json::from_str(&text).unwrap(),
                Some(Ok(_)) => {}
                other => panic!("{other:?}"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(3), next)
        .await
        .expect("a message")
}

/// The host calls who joined, as the program does, with an offer of this `ufrag`.
async fn call_next(host: &mut Socket, ufrag: &str) -> ViewerId {
    loop {
        if let ServerToHost::ViewerJoined { viewer_id: to, .. } = heard(host).await {
            let sdp = format!("v=0\r\na=ice-ufrag:{ufrag}\r\n");
            let message = SignalMessage::Offer { sdp };
            let offer = HostToServer::SignalToViewer { to, message };
            let json = serde_json::to_string(&offer).unwrap();
            host.send(Message::Text(json.into())).await.unwrap();
            return to;
        }
    }
}

/// Until the viewer has its offer.
async fn offered(viewer: &mut Socket) {
    let offer = tokio::time::timeout(Duration::from_secs(3), viewer.next()).await;
    assert!(matches!(offer, Ok(Some(Ok(Message::Text(_))))), "{offer:?}");
}

#[tokio::test]
async fn test_a_burst_from_one_address_is_refused_and_the_others_get_in() {
    let server = start(new_guard(Limits::default()));
    let (bad, good) = (client(2), client(3));
    // 30 open at once, and the connections over them are closed
    let mut open = Vec::new();
    for _ in 0..30 {
        open.push(server.connect(bad).await);
    }
    assert_eq!(server.status(bad, "/health", "").await, 0);
    assert_eq!(server.status(good, "/health", "").await, 200);
    drop(open);
    // 120 new ones; some of them are gone already
    let mut statuses = HashMap::new();
    for _ in 0..200 {
        *statuses
            .entry(server.status(bad, "/health", "").await)
            .or_insert(0) += 1;
    }
    let got_in = statuses[&200];
    assert!((85..=100).contains(&got_in), "{statuses:?}");
    assert_eq!(statuses.len(), 2, "{statuses:?}");
    for n in 3..60 {
        assert_eq!(server.status(client(n), "/health", "").await, 200);
    }
}

#[tokio::test]
async fn test_requests_and_pages_on_one_connection_have_their_limits() {
    let server = start(new_guard(Limits::default()));
    let mut stream = server.connect(client(2)).await;
    /// How many of `n` requests, one after another, are answered and refused.
    async fn count(stream: &mut TcpStream, path: &str, n: usize) -> (usize, usize) {
        let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nAccept-Encoding: gzip\r\n\r\n");
        let (mut ok, mut refused) = (0, 0);
        for _ in 0..n {
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let length = head.split("content-length: ").nth(1).unwrap();
            let length: usize = length.split("\r\n").next().unwrap().parse().unwrap();
            stream.read_exact(&mut vec![0; length]).await.unwrap();
            if head.starts_with("http/1.1 200") {
                ok += 1;
            } else {
                assert!(head.starts_with("http/1.1 429"), "{head}");
                refused += 1;
            }
        }
        (ok, refused)
    }
    let (pages, _) = count(&mut stream, "/room/x", 50).await;
    assert!((30..=32).contains(&pages), "{pages}");
    let (healthy, refused) = count(&mut stream, "/health", 100).await;
    assert!((70..=75).contains(&healthy) && refused > 0, "{healthy}");
    assert_eq!(server.status(client(3), "/room/x", "").await, 200);
}

/// The address is the connection's, whatever the headers say: neither to have more, nor to put the
/// blame on another.
#[tokio::test]
async fn test_no_header_says_who_a_client_is() {
    let server = start(new_guard(Limits::default()));
    let bad = client(2);
    let mut made = Vec::new();
    for n in 0..10 {
        let forged = format!(
            "X-Forwarded-For: 127.0.0.{0}\r\nX-Real-IP: 127.0.0.{0}\r\n\
             Forwarded: for=127.0.0.{0}\r\nCF-Connecting-IP: 127.0.0.{0}\r\n",
            100 + n
        );
        made.push(server.make_with(bad, &forged).await.map(|_| ()));
    }
    assert_eq!(made[..3], [Ok(()), Ok(()), Ok(())]);
    assert!(made[3..].iter().all(|m| *m == Err(503)), "{made:?}");
    assert!(server.make(client(100)).await.is_ok());
    server.order("block 127.0.0.2").unwrap();
    let forged = "X-Forwarded-For: 127.0.0.9\r\n";
    assert_eq!(server.status(bad, "/health", forged).await, 403);
    let forged = "X-Forwarded-For: 127.0.0.2\r\n";
    assert_eq!(server.status(client(9), "/health", forged).await, 200);
}

/// Without the server for a while, everybody comes back at once, from one house: a transmitter whose
/// room is gone and 5 viewers behind their videos. Then their Wi-Fi goes and comes, again and again.
#[tokio::test]
async fn test_everybody_back_at_once_meets_no_limit() {
    let home = client(2);
    for _restart in 0..3 {
        // The one that started again knows nobody
        let server = start(new_guard(Limits::default()));
        let gone = CreateRoomResponse {
            room_id: uuid::Uuid::new_v4().to_string(),
            host_token: uuid::Uuid::new_v4().to_string(),
        };
        assert_eq!(server.host(home, &gone).await.err(), Some(404));
        let room = server.make(home).await.expect("another room");
        let mut host = server.host(home, &room).await.expect("its host");
        for _ in 0..5 {
            let mut page = server
                .viewer(home, &gone, "?call=AbCd&live=1")
                .await
                .unwrap();
            let (code, reason) = common::CLOSE_NO_ROOM;
            assert_eq!(closed(&mut page).await, Some((code, reason.to_owned())));
        }
        // They get the new link
        let mut viewers = Vec::new();
        for n in 0..5 {
            assert_eq!(
                server
                    .status(home, "/room/x", "Accept-Encoding: gzip\r\n")
                    .await,
                200
            );
            let mut viewer = server.viewer(home, &room, "").await.expect("a place");
            call_next(&mut host, &format!("call{n}")).await;
            offered(&mut viewer).await;
            viewers.push(viewer);
        }
        for time in 0..4 {
            // Nobody said goodbye: the server believes they are all there. The transmitter too
            let mut again = server.host(home, &room).await.expect("the host again");
            assert!(
                matches!(heard(&mut again).await, ServerToHost::ViewerList { viewers, .. }
                if viewers.len() == 5)
            );
            host = again;
            let mut back = Vec::new();
            for n in 0..5 {
                let q = format!("?call=call{n}&live=1");
                let viewer = server.viewer(home, &room, &q).await;
                back.push(viewer.unwrap_or_else(|e| panic!("time {time}, viewer {n}: {e}")));
                assert!(matches!(
                    heard(&mut host).await,
                    ServerToHost::ViewerLeft { lost: true, .. }
                ));
                assert!(matches!(
                    heard(&mut host).await,
                    ServerToHost::ViewerJoined { .. }
                ));
            }
            // The WebSockets they had end, without a word that the page would take for the end
            for old in &mut viewers {
                assert_eq!(closed(old).await, None);
            }
            viewers = back;
        }
        assert_eq!(
            server.admin.state.lock().unwrap().0[&room.room_id]
                .viewers
                .len(),
            5
        );
        server.shutdown.begin();
    }
}

/// Three rooms, each with its 5 viewers, all behind one address.
#[tokio::test]
async fn test_friends_in_one_network_fill_3_rooms() {
    let server = start(new_guard(Limits::default()));
    let mut all = Vec::new();
    for _ in 0..3 {
        let room = server.make(client(2)).await.unwrap();
        all.push(server.host(client(2), &room).await.unwrap());
        for _ in 0..5 {
            all.push(server.viewer(client(2), &room, "").await.unwrap());
        }
    }
    // The 4th room has another transmitter, and its viewers may come from anywhere but there
    let room = server.make(client(3)).await.unwrap();
    let _host = server.host(client(3), &room).await.unwrap();
    assert_eq!(server.viewer(client(2), &room, "").await.err(), Some(503));
    let _viewer = server.viewer(client(4), &room, "").await.unwrap();
    drop(all.pop());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _freed = server.viewer(client(2), &room, "").await.unwrap();
}

#[tokio::test]
async fn test_30_rooms_of_30_addresses_and_no_more() {
    let server = start(new_guard(Limits::default()));
    let mut made = Vec::new();
    for n in 0..30 {
        made.push(server.make(client(10 + n)).await.unwrap());
    }
    assert_eq!(server.make(client(50)).await.err(), Some(503));
    let mut host = server.host(client(10), &made[0]).await.unwrap();
    assert!(
        server
            .order(&format!("close {}", server.numbers()[0]))
            .is_ok()
    );
    assert!(server.make(client(50)).await.is_ok(), "a place");
    let _ = host.close(None).await;
}

#[tokio::test]
async fn test_a_flood_of_messages_slows_down_only_who_sends_it() {
    let limits = Limits {
        viewer_messages: guard::Rate::new(20, 10, 1),
        ..Limits::default()
    };
    let server = start(new_guard(limits));
    let room = server.make(client(2)).await.unwrap();
    let mut host = server.host(client(2), &room).await.unwrap();
    let mut flood = server.viewer(client(3), &room, "").await.unwrap();
    let mut calm = server.viewer(client(4), &room, "").await.unwrap();
    let ice = |n: u32| {
        let text = format!(
            r#"{{"type":"signalToHost","message":{{"type":"ice","candidate":"{n}","sdpMid":"0"}}}}"#
        );
        Message::Text(text.into())
    };
    for n in 0..100 {
        flood.send(ice(n)).await.unwrap();
    }
    calm.send(ice(1000)).await.unwrap();
    let begun = std::time::Instant::now();
    let (mut from_flood, mut from_calm) = (0, None);
    while begun.elapsed() < Duration::from_secs(2) {
        let next = tokio::time::timeout(Duration::from_millis(200), heard(&mut host)).await;
        match next {
            Ok(ServerToHost::SignalFromViewer {
                from: ViewerId(0), ..
            }) => from_flood += 1,
            Ok(ServerToHost::SignalFromViewer { .. }) => from_calm = Some(begun.elapsed()),
            _ => {}
        }
    }
    // 20 at once and 10 a second: 40 in 2 s. None is lost, and nobody is closed
    assert!((35..=45).contains(&from_flood), "{from_flood}");
    assert!(
        from_calm.unwrap() < Duration::from_millis(500),
        "{from_calm:?}"
    );
    let late = tokio::time::timeout(Duration::from_secs(9), async {
        while from_flood < 100 {
            heard(&mut host).await;
            from_flood += 1;
        }
    });
    late.await.expect("the rest comes");
}

#[tokio::test]
async fn test_a_closed_room_is_over_for_everybody_and_does_not_come_back() {
    let server = start(new_guard(Limits::default()));
    let room = server.make(client(2)).await.unwrap();
    let other = server.make(client(3)).await.unwrap();
    let mut host = server.host(client(2), &room).await.unwrap();
    let mut other_host = server.host(client(3), &other).await.unwrap();
    heard(&mut host).await;
    let mut viewers = Vec::new();
    for n in 0..5 {
        viewers.push(server.viewer(client(10 + n), &room, "").await.unwrap());
        call_next(&mut host, &format!("call{n}")).await;
    }

    let list = server.order("rooms").unwrap();
    for secret in [
        &room.room_id,
        &room.host_token,
        &other.room_id,
        &other.host_token,
    ] {
        assert!(!list.contains(secret.as_str()));
    }
    let line = list
        .lines()
        .find(|line| line.ends_with("127.0.0.2"))
        .unwrap();
    let columns: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(
        columns[1..],
        ["0m", "5", "0.00", "GB", "127.0.0.2"],
        "{list}"
    );
    assert_eq!(list.lines().count(), 3);

    assert!(server.order("close 1").is_err(), "no such number");
    let said = server.order(&format!("close {}", columns[0])).unwrap();
    assert_eq!(said, format!("room {} closed", columns[0]));
    // The host's program is told to let go of each viewer, and only then that it is over
    for _ in 0..5 {
        assert!(matches!(
            heard(&mut host).await,
            ServerToHost::ViewerLeft { lost: false, .. }
        ));
    }
    assert_eq!(closed(&mut host).await, ended());
    for viewer in &mut viewers {
        assert_eq!(closed(viewer).await, ended());
    }
    // Not 404 nor 401, which would have the program make another
    assert_eq!(server.host(client(2), &room).await.err(), Some(410));
    let mut late = server
        .viewer(client(10), &room, "?call=call0&live=1")
        .await
        .unwrap();
    assert_eq!(closed(&mut late).await, ended());
    assert_eq!(server.numbers().len(), 1);
    // The other goes on
    let _viewer = server.viewer(client(10), &other, "").await.unwrap();
    heard(&mut other_host).await;
    assert!(matches!(
        heard(&mut other_host).await,
        ServerToHost::ViewerJoined { .. }
    ));
    // Who closed it may transmit again: that is what a block is for
    assert!(server.make(client(2)).await.is_ok());
}

#[tokio::test]
async fn test_a_blocked_address_is_out_with_its_rooms_and_viewers_and_back_at_the_end() {
    let server = start(new_guard(Limits::default()));
    let bad = client(2);
    let theirs = server.make(bad).await.unwrap();
    let mut their_host = server.host(bad, &theirs).await.unwrap();
    let mut their_viewer = server.viewer(client(4), &theirs, "").await.unwrap();
    let other = server.make(client(3)).await.unwrap();
    let mut other_host = server.host(client(3), &other).await.unwrap();
    let mut watching = server.viewer(bad, &other, "").await.unwrap();
    let mut good = server.viewer(client(4), &other, "").await.unwrap();
    // A connection from before, not used yet
    let mut open = server.connect(bad).await;
    open.write_all(b"GET /health HTTP/1.1\r\n").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let said = server
        .order("block 127.0.0.2 --for 2h --reason test")
        .unwrap();
    assert_eq!(
        said,
        "127.0.0.2 blocked for 2h 0m; rooms closed: 1; viewers put out: 1"
    );
    let (code, reason) = common::CLOSE_BLOCKED;
    assert_eq!(
        closed(&mut their_host).await,
        Some((code, reason.to_owned()))
    );
    for socket in [&mut their_viewer, &mut watching] {
        assert_eq!(closed(socket).await, ended());
    }
    open.write_all(b"Host: x\r\n\r\n").await.unwrap();
    let mut answer = [0; 12];
    open.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"HTTP/1.1 403");
    drop(open);
    tokio::time::sleep(Duration::from_millis(50)).await;
    // A few are told, and then there is no answer at all
    drop((their_host, watching));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.status(bad, "/health", "").await, 403);
    assert_eq!(server.make(bad).await.err(), Some(403));
    let mut held = server.connect(bad).await;
    held.write_all(b"GET /health HTTP/1.1\r\n").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.status(bad, "/health", "").await, 0, "one at a time");
    drop(held);
    tokio::time::sleep(Duration::from_millis(50)).await;
    for _ in 0..5 {
        assert_eq!(server.status(bad, "/health", "").await, 0);
    }

    // Nobody else is touched, but the other host is told that one left
    loop {
        if let ServerToHost::ViewerLeft { viewer_id, lost } = heard(&mut other_host).await {
            assert_eq!((viewer_id, lost), (ViewerId(0), false));
            break;
        }
    }
    let quiet = tokio::time::timeout(Duration::from_millis(200), good.next()).await;
    assert!(quiet.is_err(), "{quiet:?}");

    let list = server.order("blocks").unwrap();
    assert!(
        list.contains("127.0.0.2")
            && (list.contains("2h 0m") || list.contains("1h 59m"))
            && list.contains("test")
    );
    assert!(server.order("unblock 127.0.0.2").is_ok());
    assert!(server.order("unblock 127.0.0.2").is_err());
    assert!(server.make(bad).await.is_ok());
}

/// The same through the socket, as the command does it.
#[tokio::test]
async fn test_the_administrators_socket() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = std::env::temp_dir().join(format!("admin-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let us = std::fs::metadata(&dir).unwrap().uid();
    let path = dir.join("admin.sock");
    // One that was left behind
    std::fs::write(&path, "").unwrap();
    let server = start(new_guard(Limits::default()));
    server.make(client(2)).await.unwrap();
    let ask = |order: &'static str| {
        let path = path.clone();
        async move {
            let mut stream = UnixStream::connect(&path).await.unwrap();
            let _ = stream.write_all(order.as_bytes()).await;
            let _ = stream.shutdown().await;
            let mut answer = String::new();
            let _ = stream.read_to_string(&mut answer).await;
            answer
        }
    };

    let listener = admin::listen(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let serving = tokio::spawn(admin::serve_only(listener, server.admin.clone(), us));
    assert!(ask(r#"["rooms"]"#).await.starts_with("ok\nNUMBER"));
    assert_eq!(ask(r#"["blocks"]"#).await.lines().nth(1), Some("no blocks"));
    for bad in [
        "",
        "rooms",
        "[]",
        r#"["drop"]"#,
        r#"["close","x"]"#,
        r#"["block","x"]"#,
    ] {
        assert!(ask(bad).await.starts_with("error\n"), "{bad}");
    }
    serving.abort();

    // Whoever is not the one it answers to gets nothing, with the socket open to all
    let listener = admin::listen(&path).unwrap();
    tokio::spawn(admin::serve_only(listener, server.admin.clone(), us + 1));
    assert_eq!(ask(r#"["rooms"]"#).await, "");
}

/// With TURN: the page gets servers of its own with every offer, and the host none. A quota that is
/// over goes to every page of the room, and to who comes later.
#[tokio::test]
async fn test_the_relay_is_the_viewers_and_only_while_there_is_quota() {
    use crate::{
        guard::unix_now,
        relay::{Files, Quotas},
        relay_meter::{Session, Usage},
    };
    let dir = std::env::temp_dir().join(format!("relay-server-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let files = Files {
        usage: Some(dir.clone()),
        ..Files::default()
    };
    let count = |sessions: std::collections::BTreeMap<String, Session>| {
        let usage = Usage {
            beat: unix_now(),
            sessions,
            ..Usage::default()
        };
        let text = serde_json::to_string(&usage).unwrap();
        guard::write_whole(&dir.join("one.json"), &text, 0o600).unwrap();
    };
    count(Default::default());
    let secret = std::ffi::OsStr::new("turn-shared-secret-for-tests-0123456789");
    let urls = std::ffi::OsStr::new("turn:203.0.113.7:3478");
    let turn = turn::TurnConfig::load(Some(secret), None, Some(urls), None).unwrap();
    let quotas = Quotas {
        transmission: 1000,
        ..Quotas::default()
    };
    let relay = Relay::new(turn, quotas, files, Record::new(None, 1));
    let server = start_with(new_guard(Limits::default()), relay);
    let admin = &server.admin;
    let run = relay::run(Arc::clone(&admin.relay), Arc::clone(&admin.state));
    let run = tokio::spawn(run);

    async fn told(viewer: &mut Socket) -> serde_json::Value {
        let next = async {
            loop {
                if let Some(Ok(Message::Text(text))) = viewer.next().await {
                    return serde_json::from_str(&text).unwrap();
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(4), next)
            .await
            .expect("a message")
    }

    let room = server.make(client(1)).await.unwrap();
    let mut host = server.host(client(1), &room).await.unwrap();
    assert!(matches!(
        heard(&mut host).await,
        ServerToHost::ViewerList { .. }
    ));
    let mut viewer = server.viewer(client(2), &room, "").await.unwrap();
    // `call_next` reads up to ViewerJoined; here it must be the very next message
    let ServerToHost::ViewerJoined { viewer_id: to, .. } = heard(&mut host).await else {
        panic!("something before ViewerJoined");
    };
    let offer = |to| {
        let sdp = "v=0\r\na=ice-ufrag:abcd\r\n".to_owned();
        let message = SignalMessage::Offer { sdp };
        let offer = HostToServer::SignalToViewer { to, message };
        Message::Text(serde_json::to_string(&offer).unwrap().into())
    };
    host.send(offer(to)).await.unwrap();
    let servers = told(&mut viewer).await;
    assert_eq!(servers["type"], "iceServers");
    assert_eq!(servers["relayOver"], serde_json::Value::Null);
    let user = servers["servers"][0]["username"].as_str().unwrap();
    assert!(!user.contains(&room.room_id));
    assert_eq!(told(&mut viewer).await["type"], "signalFromHost");

    let session = Session {
        user: user.to_owned(),
        bytes: 1000,
        ..Session::default()
    };
    count([("1".to_owned(), session)].into());
    assert_eq!(told(&mut viewer).await["type"], "relayOver");
    host.send(offer(to)).await.unwrap();
    let servers = told(&mut viewer).await;
    assert_eq!(servers["relayOver"], true);
    assert_eq!(
        servers["servers"],
        serde_json::json!([{"urls": ["stun:203.0.113.7:3478"]}])
    );
    assert_eq!(told(&mut viewer).await["type"], "signalFromHost");

    // The administrator frees it
    let number = server.numbers()[0];
    assert!(server.order(&format!("free {}", number + 1)).is_err());
    server.order(&format!("free {number}")).unwrap();
    host.send(offer(to)).await.unwrap();
    assert_eq!(
        told(&mut viewer).await["servers"][0]["urls"][0],
        urls.to_str().unwrap()
    );
    assert!(server.order("rooms").unwrap().contains("0.00 GB free"));
    assert!(
        server
            .order("usage")
            .unwrap()
            .contains("free of the quotas")
    );
    run.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

/// The open mode, with programs of today (they send the secret and say no version) and new ones; and
/// a least version.
#[tokio::test]
async fn test_old_and_new_programs_in_the_open_mode() {
    let entry = |open, min_version| {
        Arc::new(Entry {
            secret: Secret::new(SECRET.to_owned()).unwrap(),
            open,
            min_version,
        })
    };
    let refused = |answer: Option<String>| {
        let body = answer.as_deref().and_then(|a| a.split_once("\r\n\r\n"));
        let why: Refused = serde_json::from_str(body.unwrap().1).unwrap();
        (status(answer), why.refused)
    };
    let new = "Screensharing-Version: 0.2.0\r\n";

    let server = start_for(
        entry(false, None),
        new_guard(Limits::default()),
        Relay::none(),
    );
    let answer = server.ask(client(2), "POST", "/rooms", new).await;
    assert_eq!(refused(answer), (401, Refusal::PasswordNeeded));
    let wrong = format!("{new}Authorization: Bearer x\r\n");
    let answer = server.ask(client(2), "POST", "/rooms", &wrong).await;
    assert_eq!(refused(answer), (401, Refusal::PasswordWrong));
    assert!(server.make(client(2)).await.is_ok(), "as today");
    assert!(server.make_with(client(2), new).await.is_ok());

    let server = start_for(
        entry(true, None),
        new_guard(Limits::default()),
        Relay::none(),
    );
    assert!(server.make(client(2)).await.is_ok(), "as today");
    for _ in 0..2 {
        let answer = server.ask(client(2), "POST", "/rooms", new).await;
        assert_eq!(status(answer), 200);
    }
    // The same limits
    let answer = server.ask(client(2), "POST", "/rooms", new).await;
    assert_eq!(refused(answer), (429, Refusal::TooManyRooms));
    assert_eq!(server.make(client(2)).await.err(), Some(503));
    server.order("block 127.0.0.2").unwrap();
    let answer = server.ask(client(2), "POST", "/rooms", new).await;
    assert_eq!(refused(answer), (403, Refusal::Blocked));

    let least = common::Version::parse("0.3.0");
    let server = start_for(
        entry(true, least),
        new_guard(Limits::default()),
        Relay::none(),
    );
    let answer = server.ask(client(2), "POST", "/rooms", new).await;
    assert_eq!(refused(answer), (426, Refusal::OldVersion));
    assert_eq!(server.make(client(2)).await.err(), Some(426));
    let newer = "Screensharing-Version: 0.3.1\r\n";
    let answer = server.ask(client(2), "POST", "/rooms", newer).await;
    assert_eq!(status(answer), 200);
}
