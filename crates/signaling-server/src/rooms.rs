//! State of all rooms and the rules that change it: expiring rooms, registering the host and
//! removing viewers.

use common::{Call, IceServer, ServerToHost, ServerToViewer, ViewerId};
use std::{
    collections::HashMap,
    ffi::OsStr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc::{Receiver, Sender, channel},
    time,
};
use uuid::Uuid;

pub const CAPACITY_CHANNEL: usize = 32;
pub const MAX_MESSAGE_SIZE: usize = 64 * 1024;

const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const HOST_ABSENCE_GRACE: Duration = Duration::from_secs(180);

/// Environment variable with the longest life of a room, in seconds from its creation.
pub const ROOM_MAX_LIFETIME_ENV: &str = "SCREENSHARING_ROOM_MAX_LIFETIME_SECS";
/// Without the variable: 12 hours.
pub const DEFAULT_ROOM_MAX_LIFETIME: Duration = Duration::from_secs(12 * 3600);
const ROOM_MAX_LIFETIME_RANGE: std::ops::RangeInclusive<u64> = 60..=7 * 24 * 3600;

/// The room lifetime from the variable's value, the default when it is unset.
pub fn room_max_lifetime(value: Option<&OsStr>) -> Result<Duration, String> {
    let Some(value) = value else {
        return Ok(DEFAULT_ROOM_MAX_LIFETIME);
    };
    value
        .to_str()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|secs| ROOM_MAX_LIFETIME_RANGE.contains(secs))
        .map(Duration::from_secs)
        .ok_or_else(|| {
            format!(
                "{ROOM_MAX_LIFETIME_ENV} must be whole seconds in {}..={}",
                ROOM_MAX_LIFETIME_RANGE.start(),
                ROOM_MAX_LIFETIME_RANGE.end()
            )
        })
}

pub struct Host {
    pub id: Uuid,
    pub sender: Sender<ServerToHost>,
}
pub struct Room {
    pub viewers: HashMap<ViewerId, Sender<ServerToViewer>>,
    /// The call that a viewer who came back said it had (only those here now)
    pub calls: HashMap<ViewerId, Call>,
    pub next_viewer_id: u32,
    pub host: Option<Host>,
    pub host_token: Uuid,
    pub host_absent_since: Option<Instant>,
    /// When the room was created: it closes [`room_max_lifetime`] later, host or not
    pub created: Instant,
}

pub struct AllRooms(pub HashMap<String, Room>);

pub type SharedState = Arc<Mutex<AllRooms>>;

/// Every minute, removes the rooms whose host has been away for longer than the grace period,
/// and the rooms older than `max_lifetime` (their WebSockets close with a reason).
pub async fn sweep_expired_rooms(state: SharedState, max_lifetime: Duration) {
    let mut timer = time::interval(SWEEP_INTERVAL);

    loop {
        timer.tick().await;
        {
            // .lock() in
            let mut guard = state.lock().unwrap();

            remove_expired_rooms(
                &mut guard.0,
                Instant::now(),
                HOST_ABSENCE_GRACE,
                max_lifetime,
            );
        } // .lock() out
    }
}

fn remove_expired_rooms(
    rooms: &mut HashMap<String, Room>,
    now: Instant,
    limit: Duration,
    max_lifetime: Duration,
) {
    rooms.retain(|_id, room| {
        if now.saturating_duration_since(room.created) >= max_lifetime {
            close_expired(room);
            return false;
        }
        match room.host_absent_since {
            Some(time) => now.saturating_duration_since(time) < limit,
            None => true,
        }
    });
}

/// Tells the host and the viewers that the room expired, so each closes its WebSocket with
/// the reason. If a channel is full the message is lost and the socket closes without one when
/// the room is dropped.
fn close_expired(room: &Room) {
    if let Some(host) = &room.host {
        let _ = host.sender.try_send(ServerToHost::RoomExpired);
    }
    for viewer in room.viewers.values() {
        let _ = viewer.try_send(ServerToViewer::RoomExpired);
    }
}

/// Removes a room at its host's request and tells its viewers. One whose channel is full loses the
/// message, and finds out when it comes back: the room is not there. The host's own WebSocket ends
/// with the room.
pub fn close_room(rooms: &mut HashMap<String, Room>, room_id: &str) {
    let Some(room) = rooms.remove(room_id) else {
        return;
    };
    for viewer in room.viewers.values() {
        let _ = viewer.try_send(ServerToViewer::RoomClosed);
    }
}

/// A WebSocket close frame with an application code and reason.
pub fn close_message((code, reason): (u16, &str)) -> axum::extract::ws::Message {
    axum::extract::ws::Message::Close(Some(axum::extract::ws::CloseFrame {
        code,
        reason: reason.into(),
    }))
}

/// `lost`: its page did not close the WebSocket itself.
pub fn remove_viewer(state: &SharedState, room_id: &str, id: ViewerId, lost: bool) {
    {
        // .lock in
        let mut guard = state.lock().unwrap();

        if let Some(room) = guard.0.get_mut(room_id)
            && room.viewers.remove(&id).is_some()
        {
            room.calls.remove(&id);
            if let Some(host) = &room.host {
                let _ = host.sender.try_send(ServerToHost::ViewerLeft {
                    viewer_id: id,
                    lost,
                });
            }
        }
    } // .lock out
}

/// The host's first messages: the `ice_servers`, if any, and then who is in the room, whom it may
/// have to call.
pub fn register_host(
    room: &mut Room,
    ice_servers: Option<Vec<IceServer>>,
) -> (Receiver<ServerToHost>, Uuid) {
    let id = Uuid::new_v4();
    let (sender, receiver) = channel::<ServerToHost>(CAPACITY_CHANNEL);

    if let Some(servers) = ice_servers {
        let _ = sender.try_send(ServerToHost::IceServers { servers });
    }
    let mut viewers: Vec<ViewerId> = room.viewers.keys().copied().collect();
    viewers.sort_by_key(|v| v.0);

    let calls = room.calls.iter().map(|(id, call)| (*id, call.clone()));
    let calls = Some(calls.collect());
    let _ = sender.try_send(ServerToHost::ViewerList { viewers, calls });

    room.host = Some(Host { id, sender });
    room.host_absent_since = None;
    (receiver, id)
}

/// Whether `id` is the host currently registered in the room. A host connection that was
/// replaced by a newer one is no longer the current host.
pub fn is_current_host(room: &Room, id: Uuid) -> bool {
    matches!(&room.host, Some(host) if host.id == id)
}

/// Marks the room as having no host, but only if `id_host` is still the current host, so an
/// old connection that ends does not remove the host that replaced it.
pub fn unregister_host(room: &mut Room, id_host: Uuid, now: Instant) {
    if !is_current_host(room, id_host) {
        return;
    }

    room.host = None;
    room.host_absent_since = Some(now);

    for viewer in room.viewers.values() {
        let _ = viewer.try_send(ServerToViewer::HostUnavailable);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room_with(host_absent_since: Option<Instant>) -> Room {
        Room {
            viewers: HashMap::new(),
            calls: HashMap::new(),
            next_viewer_id: 0,
            host: None,
            host_token: Uuid::new_v4(),
            host_absent_since,
            created: Instant::now(),
        }
    }

    #[test]
    fn test_room_max_lifetime_setting() {
        assert_eq!(room_max_lifetime(None), Ok(DEFAULT_ROOM_MAX_LIFETIME));
        assert_eq!(
            room_max_lifetime(Some(OsStr::new("3600"))),
            Ok(Duration::from_secs(3600))
        );
        for bad in ["", "0", "59", "604801", "12h", "-5", "3600.5"] {
            assert!(room_max_lifetime(Some(OsStr::new(bad))).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_a_room_past_its_lifetime_closes_even_with_a_host() {
        let (host_tx, mut host_rx) = channel(CAPACITY_CHANNEL);
        let (viewer_tx, mut viewer_rx) = channel(CAPACITY_CHANNEL);
        let created = Instant::now();
        let mut old = room_with(None);
        old.created = created;
        old.host = Some(Host {
            id: Uuid::new_v4(),
            sender: host_tx,
        });
        old.viewers.insert(ViewerId(0), viewer_tx);
        let mut young = room_with(None);
        young.created = created + Duration::from_secs(10);
        let mut rooms = HashMap::new();
        rooms.insert("old".to_string(), old);
        rooms.insert("young".to_string(), young);

        let lifetime = Duration::from_secs(3600);
        remove_expired_rooms(&mut rooms, created + lifetime, HOST_ABSENCE_GRACE, lifetime);

        assert!(!rooms.contains_key("old"));
        assert!(rooms.contains_key("young"), "younger than its lifetime");
        assert_eq!(host_rx.try_recv(), Ok(ServerToHost::RoomExpired));
        assert_eq!(viewer_rx.try_recv(), Ok(ServerToViewer::RoomExpired));
    }

    #[test]
    fn test_remove_expired_rooms_absent_beyond_grace() {
        let mut rooms = HashMap::new();
        let since = Instant::now();
        let grace = HOST_ABSENCE_GRACE;

        rooms.insert("room1".to_string(), room_with(Some(since)));

        // Absent beyond the grace period (1 second more)
        let now = since + grace + Duration::from_secs(1);
        remove_expired_rooms(&mut rooms, now, grace, DEFAULT_ROOM_MAX_LIFETIME);

        assert!(rooms.is_empty());
    }

    #[test]
    fn test_remove_expired_rooms_absent_within_grace() {
        let mut rooms = HashMap::new();
        let since = Instant::now();
        let grace = HOST_ABSENCE_GRACE;

        rooms.insert("room1".to_string(), room_with(Some(since)));

        // Absent for less than the grace period
        let now = since + Duration::from_secs(100);
        remove_expired_rooms(&mut rooms, now, grace, DEFAULT_ROOM_MAX_LIFETIME);

        assert_eq!(rooms.len(), 1);
        assert!(rooms.contains_key("room1"));
    }

    #[test]
    fn test_remove_expired_rooms_host_present() {
        let mut rooms = HashMap::new();
        let since = Instant::now();
        let grace = HOST_ABSENCE_GRACE;

        // Host present (host_absent_since = None)
        rooms.insert("room1".to_string(), room_with(None));

        // Not removed for absence, however long, within its lifetime (11 of 12 hours); the
        // lifetime limit is covered by test_a_room_past_its_lifetime_closes_even_with_a_host
        let now = since + Duration::from_secs(11 * 3600);
        remove_expired_rooms(&mut rooms, now, grace, DEFAULT_ROOM_MAX_LIFETIME);

        assert_eq!(rooms.len(), 1);
        assert!(rooms.contains_key("room1"));
    }

    #[test]
    fn test_remove_expired_rooms_exact_boundary_and_transition() {
        let mut rooms = HashMap::new();
        let since = Instant::now();
        let grace = HOST_ABSENCE_GRACE;

        // 1. Instant right before the grace period ends (now = since + grace - 1 ns): must keep
        rooms.insert("room1".to_string(), room_with(Some(since)));
        let now_before = since + grace - Duration::from_nanos(1);
        remove_expired_rooms(&mut rooms, now_before, grace, DEFAULT_ROOM_MAX_LIFETIME);
        assert_eq!(
            rooms.len(),
            1,
            "The room should be kept 1ns before reaching the exact grace period"
        );

        // 2. Exact boundary (now = since + grace): with '<', the delta equals the limit, giving false -> removed
        let now_exact = since + grace;
        remove_expired_rooms(&mut rooms, now_exact, grace, DEFAULT_ROOM_MAX_LIFETIME);
        assert!(
            rooms.is_empty(),
            "The room should be removed at the exact end of the grace period (now == since + grace)"
        );
    }

    #[test]
    fn test_remove_expired_rooms_isolates_expired_entry() {
        let mut rooms = HashMap::new();
        let since = Instant::now();
        let grace = HOST_ABSENCE_GRACE;

        // Room 1: absent since `since` (expires at `now`)
        rooms.insert("expired_room".to_string(), room_with(Some(since)));

        // Room 2: absent more recently (will stay valid)
        let recent = since + Duration::from_secs(100);
        rooms.insert("valid_room".to_string(), room_with(Some(recent)));

        let now = since + grace;
        remove_expired_rooms(&mut rooms, now, grace, DEFAULT_ROOM_MAX_LIFETIME);

        assert_eq!(rooms.len(), 1);
        assert!(rooms.contains_key("valid_room"));
        assert!(!rooms.contains_key("expired_room"));
    }

    #[test]
    fn test_register_host_with_viewers() {
        let mut room = room_with(None);

        // Insert five viewers (0 to 4). Since HashMap iteration order is not deterministic,
        // a sample of 5 elements lowers the chance of accidental ordering to 1 in 120 (1/5!).
        for id in [3, 0, 4, 1, 2] {
            let (tx, _rx) = channel(1);
            room.viewers.insert(ViewerId(id), tx);
        }

        let (mut rx, _id) = register_host(&mut room, None);

        let msg = rx.try_recv().expect("should receive ViewerList");
        assert_eq!(
            msg,
            ServerToHost::ViewerList {
                viewers: vec![
                    ViewerId(0),
                    ViewerId(1),
                    ViewerId(2),
                    ViewerId(3),
                    ViewerId(4),
                ],
                calls: Some(vec![]),
            }
        );
    }

    #[test]
    fn test_register_host_empty_viewers() {
        let mut room = room_with(None);

        let (mut rx, _id) = register_host(&mut room, None);

        let msg = rx.try_recv().expect("should receive an empty ViewerList");
        assert_eq!(
            msg,
            ServerToHost::ViewerList {
                viewers: vec![],
                calls: Some(vec![])
            }
        );
    }

    #[test]
    fn test_register_host_state() {
        // Start with Some(Instant::now()) to prove the function clears it
        let mut room = room_with(Some(Instant::now()));
        assert!(room.host.is_none());
        assert!(room.host_absent_since.is_some());

        let (_rx, id) = register_host(&mut room, None);

        assert!(is_current_host(&room, id));
        assert_eq!(room.host_absent_since, None);
    }

    #[test]
    fn test_register_host_replacement() {
        use tokio::sync::mpsc::error::TryRecvError;

        let mut room = room_with(None);

        let (mut rx1, id1) = register_host(&mut room, None);
        let (_rx2, id2) = register_host(&mut room, None);

        assert_ne!(id1, id2);
        assert!(is_current_host(&room, id2));

        // The first receiver still delivers the message that was queued
        let msg = rx1
            .try_recv()
            .expect("first receiver should deliver the queued message");
        assert_eq!(
            msg,
            ServerToHost::ViewerList {
                viewers: vec![],
                calls: Some(vec![])
            }
        );

        // Only then does it return TryRecvError::Disconnected, because the old sender was dropped
        assert_eq!(rx1.try_recv(), Err(TryRecvError::Disconnected));
    }

    #[test]
    fn test_is_current_host() {
        let mut room = room_with(None);
        assert!(!is_current_host(&room, Uuid::new_v4()));

        let (_rx1, id1) = register_host(&mut room, None);
        assert!(is_current_host(&room, id1));
        assert!(!is_current_host(&room, Uuid::new_v4()));

        // After a replacement, only the newest connection is the current host
        let (_rx2, id2) = register_host(&mut room, None);
        assert!(!is_current_host(&room, id1));
        assert!(is_current_host(&room, id2));
    }

    #[test]
    fn test_unregister_host_current_host_leaves() {
        let mut room = room_with(None);
        let (viewer_tx, mut viewer_rx) = channel(4);
        room.viewers.insert(ViewerId(0), viewer_tx);
        let (_rx, id) = register_host(&mut room, None);

        let now = Instant::now();
        unregister_host(&mut room, id, now);

        assert!(room.host.is_none(), "the host that left must be removed");
        assert_eq!(room.host_absent_since, Some(now));
        assert_eq!(viewer_rx.try_recv(), Ok(ServerToViewer::HostUnavailable));
    }

    #[test]
    fn test_unregister_host_old_connection_keeps_new_host() {
        use tokio::sync::mpsc::error::TryRecvError;

        let mut room = room_with(None);
        let (viewer_tx, mut viewer_rx) = channel(4);
        room.viewers.insert(ViewerId(0), viewer_tx);
        let (_rx1, id1) = register_host(&mut room, None);
        let (mut rx2, id2) = register_host(&mut room, None);

        // The replaced connection ends after the new host registered
        unregister_host(&mut room, id1, Instant::now());

        assert!(is_current_host(&room, id2), "the new host must stay");
        assert_eq!(room.host_absent_since, None);
        assert!(
            viewer_rx.try_recv().is_err(),
            "viewers must not be told the host left"
        );

        // The new host channel is still open: its queued ViewerList, then Empty (not Disconnected)
        assert!(matches!(
            rx2.try_recv(),
            Ok(ServerToHost::ViewerList { .. })
        ));
        assert_eq!(rx2.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn test_unregister_host_lets_room_expire() {
        let mut rooms = HashMap::new();
        let mut room = room_with(None);
        let (_rx, id) = register_host(&mut room, None);

        let left_at = Instant::now();
        unregister_host(&mut room, id, left_at);
        rooms.insert("room1".to_string(), room);

        // Once the host left, the room expires after the grace period
        remove_expired_rooms(
            &mut rooms,
            left_at + HOST_ABSENCE_GRACE,
            HOST_ABSENCE_GRACE,
            DEFAULT_ROOM_MAX_LIFETIME,
        );
        assert!(rooms.is_empty());
    }
}
