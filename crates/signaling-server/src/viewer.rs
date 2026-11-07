//! Viewer WebSocket: adds the viewer to the room, then relays its signaling to the host.

use crate::rooms::{
    CAPACITY_CHANNEL, MAX_MESSAGE_SIZE, Room, SharedState, close_message, remove_viewer,
};
use axum::{
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::StatusCode,
    response::Response,
};
use common::{
    CLOSE_HOST_UNAVAILABLE, CLOSE_ROOM_EXPIRED, ServerToHost, ServerToViewer, SignalMessage,
    ViewerId, ViewerToServer,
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

fn admit_viewer(room: &mut Room) -> Admission {
    let Some(host) = &room.host else {
        return Admission::NoHost;
    };
    if room.viewers.len() >= MAX_VIEWERS_PER_ROOM {
        return Admission::Unavailable;
    }
    let id = ViewerId(room.next_viewer_id);
    if host
        .sender
        .try_send(ServerToHost::ViewerJoined { viewer_id: id })
        .is_err()
    {
        return Admission::Unavailable;
    }
    let (sender, receiver) = channel::<ServerToViewer>(CAPACITY_CHANNEL);
    room.viewers.insert(id, sender);
    room.next_viewer_id += 1;
    Admission::Admitted(receiver, id)
}

pub async fn ws_viewer(
    Path(room_id): Path<String>,
    State(state): State<SharedState>,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let admission = {
        // .lock in
        let mut guard = state.lock().unwrap();
        let room = guard.0.get_mut(&room_id).ok_or(StatusCode::NOT_FOUND)?;
        admit_viewer(room)
    }; // .lock out

    match admission {
        Admission::Admitted(receiver, id) => {
            Ok(ws
                .max_message_size(MAX_MESSAGE_SIZE)
                .on_upgrade(move |socket| {
                    web_socket_upgrade_viewer(socket, receiver, id, state, room_id)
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
) {
    println!("viewer connected");

    let (mut sink, mut stream) = socket.split();

    loop {
        tokio::select! {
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

    #[test]
    fn test_a_room_without_host_refuses_the_viewer_without_taking_a_place() {
        let mut r = room(None);
        assert!(matches!(admit_viewer(&mut r), Admission::NoHost));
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
        let Admission::Admitted(_receiver, id) = admit_viewer(&mut r) else {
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
    fn test_a_full_room_refuses() {
        let (host_tx, _host_rx) = channel(CAPACITY_CHANNEL);
        let mut r = room(Some(Host {
            id: Uuid::new_v4(),
            sender: host_tx,
        }));
        for _ in 0..MAX_VIEWERS_PER_ROOM {
            assert!(matches!(admit_viewer(&mut r), Admission::Admitted(..)));
        }
        assert!(matches!(admit_viewer(&mut r), Admission::Unavailable));
        assert_eq!(r.viewers.len(), MAX_VIEWERS_PER_ROOM);
    }
}
