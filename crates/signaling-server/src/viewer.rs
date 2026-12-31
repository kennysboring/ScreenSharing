//! Viewer WebSocket: adds the viewer to the room, then relays its signaling to the host.

use crate::guard::{Guard, Place, Reading};
use crate::keepalive::{Keepalive, KeepaliveTiming, Tick};
use crate::rooms::{
    CAPACITY_CHANNEL, MAX_MESSAGE_SIZE, Room, SharedState, Viewer, close_message, message_size,
    remove_viewer, say_ended,
};
use crate::shutdown::{Shutdown, Stopping};
use crate::turn::{self, SharedTurn};
use axum::Extension;
use axum::{
    extract::{
        ConnectInfo, Path, Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{
        HeaderMap, StatusCode,
        header::{HOST, ORIGIN},
    },
    response::Response,
};
use common::{
    CLOSE_ENDED, CLOSE_HOST_UNAVAILABLE, CLOSE_NO_ROOM, CLOSE_ROOM_CLOSED, CLOSE_ROOM_EXPIRED,
    CLOSE_SERVER_SHUTTING_DOWN, Call, IceServer, ServerToHost, ServerToViewer, SignalMessage,
    ViewerId, ViewerToServer,
};
use futures_util::{SinkExt, StreamExt};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use tokio::sync::mpsc::{Receiver, channel, error::TrySendError};

/// Whether a viewer may join a room.
enum Admission {
    /// Joined: its channel and id; the host was told (ViewerJoined)
    Admitted(Receiver<ServerToViewer>, ViewerId),
    /// The room has no host: refused, so waiting viewers do not hold the room's places
    NoHost,
    /// The room is full, its address has its share, or the host cannot take the news now
    Unavailable,
}

/// The call that a page which lost its WebSocket says it had, in the URL of the next one:
/// `?call=ID&live=1`. None if the ID is not written as an ICE username fragment is (RFC 8839: 4 to
/// 256 characters of these; no host uses more than 64).
fn returning(query: &HashMap<String, String>) -> Option<Call> {
    let id = query.get("call")?;
    let written = |c: u8| c.is_ascii_alphanumeric() || c == b'+' || c == b'/';
    ((4..=64).contains(&id.len()) && id.bytes().all(written)).then(|| Call {
        id: id.clone(),
        live: query.get("live").is_some_and(|live| live == "1"),
    })
}

/// Who comes in, and from where.
struct Newcomer {
    ip: IpAddr,
    /// The viewers there already are from its address, in every room
    from_there: usize,
    call: Option<Call>,
}

/// Admits a viewer into `room`. With TURN, both sides first get the fresh `ice_servers` for
/// this connection: the host right before ViewerJoined, the viewer as its first message.
///
/// Who comes back with its call while its old WebSocket still seems open (a network that went away
/// says nothing, and the server only notices up to 45 s later) takes its own place, not another.
fn admit_viewer(
    room: &mut Room,
    guard: &Guard,
    ice_servers: Option<Vec<IceServer>>,
    who: Newcomer,
) -> Admission {
    let Newcomer {
        ip,
        from_there,
        call,
    } = who;
    let Some(host) = &room.host else {
        return Admission::NoHost;
    };
    let old = call.as_ref().and_then(|call| {
        let mut all = room.viewers.iter();
        all.find(|(_, viewer)| viewer.call.as_ref() == Some(&call.id))
            .map(|(id, viewer)| (*id, viewer.ip))
    });
    let place = Place::of(ip);
    let here = room.viewers.len() - usize::from(old.is_some());
    let from_there = from_there - usize::from(old.is_some_and(|(_, ip)| Place::of(ip) == place));
    if here >= guard.limits.viewers_per_room || from_there >= guard.limits.viewers_per_ip {
        return Admission::Unavailable;
    }
    let id = ViewerId(room.next_viewer_id);
    // It needs free places for ViewerLeft, IceServers and ViewerJoined
    if host.sender.capacity() < 3 {
        return Admission::Unavailable;
    }
    // Last: what is refused above takes nothing from it
    let back = call.as_ref().is_some_and(|call| room.had(call));
    if !guard.may_join(room.number, ip, back) {
        return Admission::Unavailable;
    }
    if let Some((old, _)) = old {
        // Its WebSocket ends for want of a sender
        room.viewers.remove(&old);
        room.calls.remove(&old);
        let _ = host.sender.try_send(ServerToHost::ViewerLeft {
            viewer_id: old,
            lost: true,
        });
    }
    if let Some(servers) = &ice_servers {
        let _ = host.sender.try_send(ServerToHost::IceServers {
            servers: servers.clone(),
        });
    }
    if host
        .sender
        .try_send(ServerToHost::ViewerJoined {
            viewer_id: id,
            call: call.clone(),
        })
        .is_err()
    {
        return Admission::Unavailable;
    }
    let (sender, receiver) = channel::<ServerToViewer>(CAPACITY_CHANNEL);
    if let Some(servers) = ice_servers {
        let _ = sender.try_send(ServerToViewer::IceServers { servers });
    }
    let viewer = Viewer {
        sender,
        ip,
        call: call.as_ref().map(|call| call.id.clone()),
    };
    room.viewers.insert(id, viewer);
    if let Some(call) = call {
        room.calls.insert(id, call);
    }
    room.next_viewer_id += 1;
    Admission::Admitted(receiver, id)
}

/// Whether the page that opened the WebSocket came from this server: its Origin's host[:port]
/// equals the request's Host (browsers always send Origin on a WebSocket). Stops other sites'
/// pages from connecting viewers through their visitors' browsers.
fn same_origin(headers: &HeaderMap) -> bool {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let (Some(origin), Some(host)) = (header(ORIGIN), header(HOST)) else {
        return false;
    };
    let Some(authority) = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
    else {
        return false;
    };
    !authority.is_empty() && authority.eq_ignore_ascii_case(host)
}

#[allow(clippy::too_many_arguments)] // one per extractor
pub async fn ws_viewer(
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    Path(room_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    State(state): State<SharedState>,
    Extension(turn): Extension<SharedTurn>,
    Extension(guard): Extension<Arc<Guard>>,
    Extension(shutdown): Extension<Shutdown>,
    Extension(keepalive): Extension<KeepaliveTiming>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    if !same_origin(&headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    let ice_servers = turn::fresh(&turn);
    let admission = {
        // .lock in
        let mut rooms = state.lock().unwrap();
        // Asked with the rooms held, as the administrator's orders are: none comes in between
        if guard.is_blocked(from.ip()) {
            return Err(StatusCode::FORBIDDEN);
        }
        let who = Newcomer {
            ip: from.ip(),
            from_there: rooms.viewers_from(Place::of(from.ip())),
            call: returning(&query),
        };
        let room = rooms.0.get_mut(&room_id);
        room.map(|room| admit_viewer(room, &guard, ice_servers, who))
    }; // .lock out

    let Some(admission) = admission else {
        // Upgraded only to say so: a page is not told the status of a refused WebSocket, and could
        // not tell this from a server that does not answer
        let why = if guard.has_ended(&room_id) {
            CLOSE_ENDED
        } else {
            CLOSE_NO_ROOM
        };
        return Ok(ws.on_upgrade(move |mut socket| async move {
            let _ = socket.send(close_message(why)).await;
        }));
    };
    match admission {
        Admission::Admitted(receiver, id) => {
            let stopping = shutdown.listener();
            Ok(ws
                .max_message_size(MAX_MESSAGE_SIZE)
                .on_upgrade(move |socket| {
                    let who = (id, from.ip());
                    web_socket_upgrade_viewer(
                        socket, receiver, who, state, room_id, stopping, keepalive, guard,
                    )
                }))
        }
        // Upgraded only to say why and close: the page waits and tries again
        Admission::NoHost => Ok(ws.on_upgrade(|mut socket| async move {
            if let Ok(json) = serde_json::to_string(&ServerToViewer::HostUnavailable) {
                let _ = socket.send(Message::Text(json.into())).await;
            }
            let _ = socket.send(close_message(CLOSE_HOST_UNAVAILABLE)).await;
        })),
        Admission::Unavailable => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

#[allow(clippy::too_many_arguments)] // all it lives with
async fn web_socket_upgrade_viewer(
    socket: WebSocket,
    mut receiver: Receiver<ServerToViewer>,
    (id, ip): (ViewerId, IpAddr),
    state: SharedState,
    room_id: String,
    mut stopping: Stopping,
    keepalive: KeepaliveTiming,
    guard: Arc<Guard>,
) {
    println!("viewer connected");

    let (mut sink, mut stream) = socket.split();
    let mut keepalive = Keepalive::new(keepalive);
    let mut reading = Reading::new(guard.limits.viewer_messages);
    // Whether the page closed it: it was closed itself, or it is starting again
    let mut left = false;

    loop {
        tokio::select! {
            () = stopping.wait() => {
                let _ = sink.send(close_message(CLOSE_SERVER_SHUTTING_DOWN)).await;
                break;
            }
            ws_receiver = receiver.recv() => {
                match ws_receiver {
                    Some(ServerToViewer::RoomExpired) => {
                        let _ = sink.send(close_message(CLOSE_ROOM_EXPIRED)).await;
                        break;
                    }
                    Some(ServerToViewer::RoomClosed) => {
                        let _ = sink.send(close_message(CLOSE_ROOM_CLOSED)).await;
                        break;
                    }
                    Some(msg) => {
                        let Ok(serialize) = serde_json::to_string(&msg) else { break; };
                        let Ok(_) = sink.send(Message::Text(serialize.into())).await else { break; };
                    },
                    None => {
                        // The room is gone, this one was put out, or it is back on another WebSocket
                        if guard.has_ended(&room_id) || guard.is_blocked(ip) {
                            say_ended(&mut sink, &mut stream).await;
                        }
                        break;
                    }
                }
            },
            () = tokio::time::sleep_until(reading.until), if !reading.ready() => {}
            ws_stream = stream.next(), if reading.ready() => {
                if let Some(Ok(message)) = &ws_stream {
                    reading.came(message_size(message));
                }
                match ws_stream {
                    Some(Ok(Message::Text(msg))) => if !handle_viewer_message(&msg, &state, &room_id, id) {break;},
                    Some(Ok(Message::Pong(_))) => keepalive.pong(),
                    Some(Ok(Message::Close(_))) => { left = true; break; }
                    Some(Err(_)) => break,
                    None => break,
                    _ => continue,
                }
            }
            tick = keepalive.tick() => match tick {
                Tick::Ping => if sink.send(Message::Ping(Default::default())).await.is_err() { break; },
                Tick::Dead => {
                    // Gone without closing (its network, most likely): free its place and
                    // tell the host (ViewerLeft, below)
                    println!("viewer: no pong within the keepalive timeout, closing");
                    break;
                }
            }
        }
    }

    remove_viewer(&state, &room_id, id, !left);
}

fn handle_viewer_message(msg: &str, state: &SharedState, room_id: &str, id: ViewerId) -> bool {
    let signal_message = match serde_json::from_str::<ViewerToServer>(msg) {
        Ok(ViewerToServer::SignalToHost { message }) => match message {
            SignalMessage::Answer { .. } | SignalMessage::Ice { .. } => message,
            SignalMessage::Offer { .. } => return false,
        },
        Err(_) => return false,
    };

    {
        // .lock in
        let guard = state.lock().unwrap();

        let Some(room) = guard.0.get(room_id) else {
            return true;
        };
        let Some(host) = &room.host else { return true };

        let server_message = ServerToHost::SignalFromViewer {
            from: id,
            message: signal_message,
        };

        match host.sender.try_send(server_message) {
            Ok(_) => {}
            Err(TrySendError::Full(_)) => return false,
            Err(TrySendError::Closed(_)) => return true,
        }
    } // .lock out
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rooms::Host;
    use std::time::Instant;
    use uuid::Uuid;

    fn room(host: Option<Host>) -> Room {
        Room {
            host,
            host_absent_since: None,
            ..Room::new(1, HERE, Uuid::new_v4())
        }
    }

    const HERE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    fn guard() -> Arc<Guard> {
        let limits = crate::guard::Limits::default();
        Arc::new(Guard::new(limits, std::time::Duration::from_secs(3600)))
    }

    /// The first viewer of `ip` that comes with `call`.
    fn from(ip: IpAddr, call: Option<Call>) -> Newcomer {
        Newcomer {
            ip,
            from_there: 0,
            call,
        }
    }

    fn headers(origin: Option<&str>, host: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(o) = origin {
            h.insert(ORIGIN, o.parse().unwrap());
        }
        if let Some(v) = host {
            h.insert(HOST, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn test_same_origin_accepts_this_server() {
        for (origin, host) in [
            ("https://203.0.113.7", "203.0.113.7"),
            ("http://192.168.1.106:3000", "192.168.1.106:3000"),
            ("https://[2001:db8::1]:8443", "[2001:db8::1]:8443"),
            ("https://Example.COM", "example.com"),
        ] {
            assert!(same_origin(&headers(Some(origin), Some(host))), "{origin}");
        }
    }

    #[test]
    fn test_same_origin_refuses_other_sites_and_missing_headers() {
        for (origin, host) in [
            (Some("https://evil.example"), Some("203.0.113.7")),
            (Some("https://203.0.113.7:8443"), Some("203.0.113.7")),
            (
                Some("https://203.0.113.7.evil.example"),
                Some("203.0.113.7"),
            ),
            (Some("null"), Some("203.0.113.7")),
            (Some("file://"), Some("203.0.113.7")),
            (Some("https://"), Some("")),
            (None, Some("203.0.113.7")),
            (Some("https://203.0.113.7"), None),
        ] {
            assert!(
                !same_origin(&headers(origin, host)),
                "{origin:?} / {host:?}"
            );
        }
    }

    #[test]
    fn test_a_room_without_host_refuses_the_viewer_without_taking_a_place() {
        let mut r = room(None);
        assert!(matches!(
            admit_viewer(&mut r, &guard(), None, from(HERE, None)),
            Admission::NoHost
        ));
        assert!(r.viewers.is_empty());
        assert_eq!(r.next_viewer_id, 0);
    }

    #[test]
    fn test_a_room_with_host_admits_and_tells_the_host() {
        let (host_tx, mut host_rx) = channel(CAPACITY_CHANNEL);
        let mut r = room(Some(Host {
            id: Uuid::new_v4(),
            sender: host_tx,
            ip: HERE,
        }));
        let Admission::Admitted(_receiver, id) =
            admit_viewer(&mut r, &guard(), None, from(HERE, None))
        else {
            panic!("should be admitted");
        };
        assert_eq!(id, ViewerId(0));
        assert_eq!(r.viewers.len(), 1);
        assert_eq!(
            host_rx.try_recv(),
            Ok(ServerToHost::ViewerJoined {
                viewer_id: ViewerId(0),
                call: None,
            })
        );
    }

    #[test]
    fn test_with_turn_both_sides_get_the_servers_first() {
        let (host_tx, mut host_rx) = channel(CAPACITY_CHANNEL);
        let mut r = room(Some(Host {
            id: Uuid::new_v4(),
            sender: host_tx,
            ip: HERE,
        }));
        let servers = vec![IceServer {
            urls: vec!["turn:203.0.113.7:3478".to_string()],
            username: Some("1700021600:abc".to_string()),
            credential: Some("cred".to_string()),
        }];
        let Admission::Admitted(mut viewer_rx, id) =
            admit_viewer(&mut r, &guard(), Some(servers.clone()), from(HERE, None))
        else {
            panic!("should be admitted");
        };
        assert_eq!(
            host_rx.try_recv(),
            Ok(ServerToHost::IceServers {
                servers: servers.clone()
            })
        );
        assert_eq!(
            host_rx.try_recv(),
            Ok(ServerToHost::ViewerJoined {
                viewer_id: id,
                call: None
            })
        );
        assert_eq!(
            viewer_rx.try_recv(),
            Ok(ServerToViewer::IceServers { servers })
        );
    }

    /// A viewer who has the call `id`, and the host's messages up to then read.
    fn with_call(r: &mut Room, g: &Guard, ip: IpAddr, id: &str) -> ViewerId {
        let from_there = r.viewers_from(Place::of(ip));
        let who = Newcomer {
            ip,
            from_there,
            call: None,
        };
        let Admission::Admitted(_, viewer) = admit_viewer(r, g, None, who) else {
            panic!("admitted");
        };
        r.called(viewer, id);
        viewer
    }

    /// The Wi-Fi of 5 viewers goes and comes back before the server notices, again and again: each
    /// takes its own place, and no limit is in the way, not even that of joins.
    #[tokio::test(start_paused = true)]
    async fn test_5_viewers_back_before_the_server_noticed_take_their_places() {
        let (host_tx, mut host_rx) = channel(CAPACITY_CHANNEL);
        let mut r = room(Some(Host {
            id: Uuid::new_v4(),
            sender: host_tx,
            ip: HERE,
        }));
        let g = guard();
        for n in 0..5 {
            with_call(&mut r, &g, HERE, &format!("call{n}"));
        }
        while host_rx.try_recv().is_ok() {}
        for round in 0..6_u32 {
            for n in 0..5 {
                let call = Call {
                    id: format!("call{n}"),
                    live: true,
                };
                let who = Newcomer {
                    ip: HERE,
                    from_there: 15,
                    call: Some(call.clone()),
                };
                let old = ViewerId(round * 5 + n);
                let Admission::Admitted(_, new) = admit_viewer(&mut r, &g, None, who) else {
                    panic!("round {round}, viewer {n}");
                };
                assert_eq!(new, ViewerId(old.0 + 5));
                // The host hears of it as it would had the server noticed
                let left = ServerToHost::ViewerLeft {
                    viewer_id: old,
                    lost: true,
                };
                let joined = ServerToHost::ViewerJoined {
                    viewer_id: new,
                    call: Some(call),
                };
                assert_eq!(host_rx.try_recv(), Ok(left));
                assert_eq!(host_rx.try_recv(), Ok(joined));
            }
            assert_eq!(r.viewers.len(), 5);
        }
        // A stranger finds it full, and so does a call that is not of this room
        let stranger = Call {
            id: "other".to_owned(),
            live: true,
        };
        for call in [None, Some(stranger)] {
            let refused = admit_viewer(&mut r, &g, None, from(HERE, call));
            assert!(matches!(refused, Admission::Unavailable));
        }
    }

    #[test]
    fn test_one_address_has_15_viewers_in_all_the_rooms() {
        let (host_tx, _host_rx) = channel(CAPACITY_CHANNEL);
        let mut r = room(Some(Host {
            id: Uuid::new_v4(),
            sender: host_tx,
            ip: HERE,
        }));
        let g = guard();
        let who = |from_there| Newcomer {
            ip: HERE,
            from_there,
            call: None,
        };
        let refused = admit_viewer(&mut r, &g, None, who(15));
        assert!(matches!(refused, Admission::Unavailable));
        let last = admit_viewer(&mut r, &g, None, who(14));
        assert!(matches!(last, Admission::Admitted(..)));
    }

    #[test]
    fn test_a_full_room_refuses() {
        let (host_tx, _host_rx) = channel(CAPACITY_CHANNEL);
        let mut r = room(Some(Host {
            id: Uuid::new_v4(),
            sender: host_tx,
            ip: HERE,
        }));
        for _ in 0..5 {
            assert!(matches!(
                admit_viewer(&mut r, &guard(), None, from(HERE, None)),
                Admission::Admitted(..)
            ));
        }
        assert!(matches!(
            admit_viewer(&mut r, &guard(), None, from(HERE, None)),
            Admission::Unavailable
        ));
        assert_eq!(r.viewers.len(), 5);
    }
    // ---- Keepalive over a real server and WebSocket clients ----

    /// A server on a free local port with the viewer route, a per-IP limit, and a 100 ms ping
    /// with a 300 ms pong timeout; a room "r" whose host is the returned receiver.
    async fn keepalive_server() -> (
        std::net::SocketAddr,
        crate::limits::IpLimit,
        tokio::sync::mpsc::Receiver<ServerToHost>,
        axum_server::Handle<std::net::SocketAddr>,
    ) {
        let (addr, limit, host_rx, handle, _) = served_room().await;
        (addr, limit, host_rx, handle)
    }

    /// The same, with the rooms.
    async fn served_room() -> (
        std::net::SocketAddr,
        crate::limits::IpLimit,
        tokio::sync::mpsc::Receiver<ServerToHost>,
        axum_server::Handle<std::net::SocketAddr>,
        SharedState,
    ) {
        use axum::{Router, routing::get};
        let (host_tx, host_rx) = channel(CAPACITY_CHANNEL);
        let state: SharedState = std::sync::Arc::new(std::sync::Mutex::new(
            crate::rooms::AllRooms(HashMap::from([(
                "r".to_owned(),
                room(Some(Host {
                    id: Uuid::new_v4(),
                    sender: host_tx,
                    ip: HERE,
                })),
            )])),
        ));
        let app = Router::new()
            .route("/ws/viewer/{room_id}", get(ws_viewer))
            .layer(Extension(SharedTurn::new(None)))
            .layer(Extension(guard()))
            .layer(Extension(Shutdown::new()))
            .layer(Extension(KeepaliveTiming {
                ping_every: std::time::Duration::from_millis(100),
                pong_within: std::time::Duration::from_millis(300),
            }))
            .with_state(std::sync::Arc::clone(&state));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let limit = crate::limits::IpLimit::only(4);
        let handle = axum_server::Handle::new();
        let server = crate::limits::plain_server(
            listener,
            limit.clone(),
            crate::limits::HEADER_READ_TIMEOUT,
        )
        .expect("server")
        .handle(handle.clone());
        tokio::spawn(server.serve(app.into_make_service_with_connect_info::<SocketAddr>()));
        (addr, limit, host_rx, handle, state)
    }

    /// A viewer's WebSocket to room "r", as the page opens it (same Origin).
    async fn viewer_socket(
        addr: std::net::SocketAddr,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        returning_socket(addr, "").await
    }

    /// The same, with this `query`.
    async fn returning_socket(
        addr: std::net::SocketAddr,
        query: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = format!("ws://{addr}/ws/viewer/r{query}")
            .into_client_request()
            .expect("request");
        request
            .headers_mut()
            .insert(ORIGIN, format!("http://{addr}").parse().expect("origin"));
        tokio_tungstenite::connect_async(request)
            .await
            .expect("connect")
            .0
    }

    /// The next message the host gets other than ViewerJoined, within `wait`.
    async fn host_hears(
        rx: &mut tokio::sync::mpsc::Receiver<ServerToHost>,
        wait: std::time::Duration,
    ) -> Option<ServerToHost> {
        tokio::time::timeout(wait, async {
            loop {
                match rx.recv().await {
                    Some(ServerToHost::ViewerJoined { .. }) => continue,
                    other => return other,
                }
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// How the server closes a viewer's WebSocket: the code, and the reason.
    async fn closed_with(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> (u16, String) {
        use tokio_tungstenite::tungstenite::Message;
        let end = async {
            loop {
                match socket.next().await {
                    Some(Ok(Message::Close(Some(frame)))) => {
                        return (u16::from(frame.code), frame.reason.to_string());
                    }
                    Some(Ok(_)) => {}
                    other => panic!("no close frame: {other:?}"),
                }
            }
        };
        let limit = std::time::Duration::from_secs(2);
        tokio::time::timeout(limit, end).await.expect("closed")
    }

    #[tokio::test]
    async fn test_viewers_of_a_closed_room_are_told_and_so_is_who_comes_later() {
        let (addr, limit, _host_rx, handle, state) = served_room().await;
        let (mut one, mut two) = (viewer_socket(addr).await, viewer_socket(addr).await);
        crate::rooms::close_room(&mut state.lock().unwrap().0, "r");
        for socket in [&mut one, &mut two] {
            let (code, reason) = closed_with(socket).await;
            assert_eq!((code, reason.as_str()), CLOSE_ROOM_CLOSED);
        }
        let mut late = viewer_socket(addr).await;
        let (code, reason) = closed_with(&mut late).await;
        assert_eq!((code, reason.as_str()), CLOSE_NO_ROOM);
        // Nobody's place on the server is held
        let until = Instant::now() + std::time::Duration::from_secs(2);
        while limit.open(addr.ip()) != 0 {
            assert!(Instant::now() < until, "a place not freed");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn test_a_viewer_that_stops_answering_is_closed_and_the_host_told() {
        let (addr, limit, mut host_rx, handle) = keepalive_server().await;
        let ip = addr.ip();
        // From before the connection: the server counts from when it accepts the WebSocket, which
        // is a little before this side knows (from after it, the 300 ms came out as 299.85)
        let started = std::time::Instant::now();
        // Connected, then never read again: no pong goes back (the client answers pings only
        // while it reads), and the TCP connection stays open on this side
        let socket = viewer_socket(addr).await;
        assert_eq!(limit.open(ip), 1);
        let heard = host_hears(&mut host_rx, std::time::Duration::from_secs(3)).await;
        assert_eq!(
            heard,
            Some(ServerToHost::ViewerLeft {
                viewer_id: ViewerId(0),
                lost: true,
            })
        );
        // At the first tick with 300 ms or more without a pong, the third (and some slack); that
        // it is neither sooner nor later is keepalive's test, in virtual time
        let after = started.elapsed();
        assert!(
            after >= std::time::Duration::from_millis(300)
                && after < std::time::Duration::from_millis(1500),
            "{after:?}"
        );
        // The server closed its side: the IP's place is free again
        let freed = std::time::Instant::now();
        while limit.open(ip) != 0 {
            assert!(
                freed.elapsed() < std::time::Duration::from_secs(2),
                "place not freed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        drop(socket);
        handle.shutdown();
    }

    #[tokio::test]
    async fn test_a_viewer_that_answers_pings_stays_connected() {
        let (addr, limit, mut host_rx, handle) = keepalive_server().await;
        // Split as the streamer's client is, reading only its stream half for 1.5 s:
        // tungstenite answers each ping with a pong as it reads
        let (mut sink, mut stream) = viewer_socket(addr).await.split();
        let mut pings = 0;
        let until = tokio::time::Instant::now() + std::time::Duration::from_millis(1500);
        while let Ok(Some(message)) = tokio::time::timeout_at(until, stream.next()).await {
            match message.expect("a message") {
                tokio_tungstenite::tungstenite::Message::Ping(_) => pings += 1,
                tokio_tungstenite::tungstenite::Message::Close(_) => panic!("closed"),
                _ => {}
            }
        }
        assert!(pings >= 10, "{pings} pings in 1.5 s");
        assert_eq!(
            host_hears(&mut host_rx, std::time::Duration::from_millis(100)).await,
            None
        );
        assert_eq!(limit.open(addr.ip()), 1, "still connected");
        // Its own close is the usual ViewerLeft
        sink.close().await.expect("close");
        assert_eq!(
            host_hears(&mut host_rx, std::time::Duration::from_secs(2)).await,
            Some(ServerToHost::ViewerLeft {
                viewer_id: ViewerId(0),
                lost: false,
            })
        );
        handle.shutdown();
    }

    #[test]
    fn test_only_a_call_written_as_one_is_told() {
        let said = |pairs: &[(&str, &str)]| {
            let pairs = pairs.iter().map(|&(k, v)| (k.to_owned(), v.to_owned()));
            returning(&pairs.collect()).map(|call| (call.id, call.live))
        };
        let id = "AbCd+/12".to_owned();
        assert_eq!(
            said(&[("call", &id), ("live", "1")]),
            Some((id.clone(), true))
        );
        assert_eq!(
            said(&[("call", &id), ("live", "0")]),
            Some((id.clone(), false))
        );
        assert_eq!(said(&[("call", &id)]), Some((id, false)));
        assert_eq!(said(&[("live", "1")]), None);
        for bad in ["", "abc", "<script>", "a b c d", &"a".repeat(65)] {
            assert_eq!(said(&[("call", bad), ("live", "1")]), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn test_who_comes_back_says_what_call_it_had_to_this_host_and_to_the_next() {
        let (addr, _limit, mut host_rx, handle, state) = served_room().await;
        let first = viewer_socket(addr).await;
        let back = returning_socket(addr, "?call=AbCd%2B&live=1").await;
        let call = Call {
            id: "AbCd+".to_owned(),
            live: true,
        };
        for (id, call) in [(0, None), (1, Some(call.clone()))] {
            let viewer_id = ViewerId(id);
            let joined = ServerToHost::ViewerJoined { viewer_id, call };
            assert_eq!(host_rx.recv().await, Some(joined));
        }
        let mut next = {
            let mut guard = state.lock().unwrap();
            crate::rooms::register_host(guard.0.get_mut("r").unwrap(), HERE, None).0
        };
        assert_eq!(
            next.recv().await,
            Some(ServerToHost::ViewerList {
                viewers: vec![ViewerId(0), ViewerId(1)],
                calls: Some(vec![(ViewerId(1), call)]),
            })
        );
        // One whose connection breaks may still be watching
        drop(back);
        assert_eq!(
            next.recv().await,
            Some(ServerToHost::ViewerLeft {
                viewer_id: ViewerId(1),
                lost: true
            })
        );
        assert!(state.lock().unwrap().0["r"].calls.is_empty());
        drop(first);
        handle.shutdown();
    }
}
