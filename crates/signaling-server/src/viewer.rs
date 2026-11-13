//! Viewer WebSocket: adds the viewer to the room, then relays its signaling to the host.

use crate::rooms::{
    CAPACITY_CHANNEL, MAX_MESSAGE_SIZE, Room, SharedState, close_message, remove_viewer,
};
use crate::shutdown::{Shutdown, Stopping};
use crate::turn::{self, SharedTurn};
use axum::Extension;
use axum::{
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{
        HeaderMap, StatusCode,
        header::{HOST, ORIGIN},
    },
    response::Response,
};
use common::{
    CLOSE_HOST_UNAVAILABLE, CLOSE_ROOM_EXPIRED, CLOSE_SERVER_SHUTTING_DOWN, IceServer,
    ServerToHost, ServerToViewer, SignalMessage, ViewerId, ViewerToServer,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc::{Receiver, channel, error::TrySendError};

const MAX_VIEWERS_PER_ROOM: usize = 5;

/// Whether a viewer may join a room.
enum Admission {
    /// Joined: its channel and id; the host was told (ViewerJoined)
    Admitted(Receiver<ServerToViewer>, ViewerId),
    /// The room has no host: refused, so waiting viewers do not hold the room's places
    NoHost,
    /// The room is full, or the host cannot take the news now
    Unavailable,
}

/// Admits a viewer into `room`. With TURN, both sides first get the fresh `ice_servers` for
/// this connection: the host right before ViewerJoined, the viewer as its first message.
fn admit_viewer(room: &mut Room, ice_servers: Option<Vec<IceServer>>) -> Admission {
    let Some(host) = &room.host else {
        return Admission::NoHost;
    };
    if room.viewers.len() >= MAX_VIEWERS_PER_ROOM {
        return Admission::Unavailable;
    }
    let id = ViewerId(room.next_viewer_id);
    // A full channel needs 2 free places, IceServers and ViewerJoined
    if host.sender.capacity() < 2 {
        return Admission::Unavailable;
    }
    if let Some(servers) = &ice_servers {
        let _ = host.sender.try_send(ServerToHost::IceServers {
            servers: servers.clone(),
        });
    }
    if host
        .sender
        .try_send(ServerToHost::ViewerJoined { viewer_id: id })
        .is_err()
    {
        return Admission::Unavailable;
    }
    let (sender, receiver) = channel::<ServerToViewer>(CAPACITY_CHANNEL);
    if let Some(servers) = ice_servers {
        let _ = sender.try_send(ServerToViewer::IceServers { servers });
    }
    room.viewers.insert(id, sender);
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

pub async fn ws_viewer(
    Path(room_id): Path<String>,
    State(state): State<SharedState>,
    Extension(turn): Extension<SharedTurn>,
    Extension(shutdown): Extension<Shutdown>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    if !same_origin(&headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    let ice_servers = turn::fresh(&turn);
    let admission = {
        // .lock in
        let mut guard = state.lock().unwrap();
        let room = guard.0.get_mut(&room_id).ok_or(StatusCode::NOT_FOUND)?;
        admit_viewer(room, ice_servers)
    }; // .lock out

    match admission {
        Admission::Admitted(receiver, id) => {
            let stopping = shutdown.listener();
            Ok(ws
                .max_message_size(MAX_MESSAGE_SIZE)
                .on_upgrade(move |socket| {
                    web_socket_upgrade_viewer(socket, receiver, id, state, room_id, stopping)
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

async fn web_socket_upgrade_viewer(
    socket: WebSocket,
    mut receiver: Receiver<ServerToViewer>,
    id: ViewerId,
    state: SharedState,
    room_id: String,
    mut stopping: Stopping,
) {
    println!("viewer connected");

    let (mut sink, mut stream) = socket.split();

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
                    Some(msg) => {
                        let Ok(serialize) = serde_json::to_string(&msg) else { break; };
                        let Ok(_) = sink.send(Message::Text(serialize.into())).await else { break; };
                    },
                    None => break,
                }
            },
            ws_stream = stream.next() => {
                match ws_stream {
                    Some(Ok(Message::Text(msg))) => if !handle_viewer_message(&msg, &state, &room_id, id) {break;},
                    Some(Ok(Message::Close(_))) => break,
                    Some(Err(_)) => break,
                    None => break,
                    _ => continue,
                }
            }
        }
    }

    remove_viewer(&state, &room_id, id);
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
    use std::{collections::HashMap, time::Instant};
    use uuid::Uuid;

    fn room(host: Option<Host>) -> Room {
        Room {
            viewers: HashMap::new(),
            next_viewer_id: 0,
            host,
            host_token: Uuid::new_v4(),
            host_absent_since: None,
            created: Instant::now(),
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
        assert!(matches!(admit_viewer(&mut r, None), Admission::NoHost));
        assert!(r.viewers.is_empty());
        assert_eq!(r.next_viewer_id, 0);
    }

    #[test]
    fn test_a_room_with_host_admits_and_tells_the_host() {
        let (host_tx, mut host_rx) = channel(CAPACITY_CHANNEL);
        let mut r = room(Some(Host {
            id: Uuid::new_v4(),
            sender: host_tx,
        }));
        let Admission::Admitted(_receiver, id) = admit_viewer(&mut r, None) else {
            panic!("should be admitted");
        };
        assert_eq!(id, ViewerId(0));
        assert_eq!(r.viewers.len(), 1);
        assert_eq!(
            host_rx.try_recv(),
            Ok(ServerToHost::ViewerJoined {
                viewer_id: ViewerId(0)
            })
        );
    }

    #[test]
    fn test_with_turn_both_sides_get_the_servers_first() {
        let (host_tx, mut host_rx) = channel(CAPACITY_CHANNEL);
        let mut r = room(Some(Host {
            id: Uuid::new_v4(),
            sender: host_tx,
        }));
        let servers = vec![IceServer {
            urls: vec!["turn:203.0.113.7:3478".to_string()],
            username: Some("1700021600:abc".to_string()),
            credential: Some("cred".to_string()),
        }];
        let Admission::Admitted(mut viewer_rx, id) = admit_viewer(&mut r, Some(servers.clone()))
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
            Ok(ServerToHost::ViewerJoined { viewer_id: id })
        );
        assert_eq!(
            viewer_rx.try_recv(),
            Ok(ServerToViewer::IceServers { servers })
        );
    }

    #[test]
    fn test_a_full_room_refuses() {
        let (host_tx, _host_rx) = channel(CAPACITY_CHANNEL);
        let mut r = room(Some(Host {
            id: Uuid::new_v4(),
            sender: host_tx,
        }));
        for _ in 0..MAX_VIEWERS_PER_ROOM {
            assert!(matches!(
                admit_viewer(&mut r, None),
                Admission::Admitted(..)
            ));
        }
        assert!(matches!(admit_viewer(&mut r, None), Admission::Unavailable));
        assert_eq!(r.viewers.len(), MAX_VIEWERS_PER_ROOM);
    }
}
