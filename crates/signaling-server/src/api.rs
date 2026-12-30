//! Plain HTTP routes: health check, creating and closing a room, and the viewer page.

use crate::{
    host::{extract_token, host_token_matches},
    rooms::{self, Room, SharedState},
};
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, CACHE_CONTROL, REFERRER_POLICY},
    },
    response::{Html, IntoResponse},
};
use common::{CreateRoomResponse, secret::Secret};
use std::{collections::HashMap, sync::Arc, time::Instant};
use uuid::Uuid;

const MAX_ROOMS: usize = 10;

pub async fn health_check() -> &'static str {
    "alive"
}

/// The `Authorization: Bearer <value>` value, if the header is exactly that.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

/// Creates a room, only for a client that sends the room secret.
pub async fn create_room(
    State(state): State<SharedState>,
    Extension(secret): Extension<Arc<Secret>>,
    headers: HeaderMap,
) -> Result<Json<CreateRoomResponse>, StatusCode> {
    if !bearer(&headers).is_some_and(|value| secret.matches(value)) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let room_id: String = Uuid::new_v4().to_string();
    let host_token: Uuid = Uuid::new_v4();

    let response = CreateRoomResponse {
        room_id: room_id.clone(),
        host_token: host_token.to_string(),
    };

    {
        // .lock in
        let mut guard = state.lock().unwrap();

        if guard.0.len() >= MAX_ROOMS {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }

        guard.0.insert(
            room_id,
            Room {
                viewers: HashMap::new(),
                calls: HashMap::new(),
                next_viewer_id: 0,
                host: None,
                host_token,
                host_absent_since: Some(Instant::now()),
                created: Instant::now(),
            },
        );
    } // .lock out

    Ok(Json(response))
}

/// Closes a room at once, only for its host: the one with the token its creation answered. The link
/// is then good for nothing, and the viewers are told.
pub async fn close_room(
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
    headers: HeaderMap,
) -> StatusCode {
    let Some(token) = extract_token(&headers) else {
        return StatusCode::UNAUTHORIZED;
    };
    // .lock in
    let mut guard = state.lock().unwrap();
    match guard.0.get(&room_id) {
        None => StatusCode::NOT_FOUND,
        Some(room) if !host_token_matches(room.host_token, token) => StatusCode::UNAUTHORIZED,
        Some(_) => {
            rooms::close_room(&mut guard.0, &room_id);
            StatusCode::NO_CONTENT
        }
    }
} // .lock out

/// The viewer page. Its URL holds the room id, the only key to the room: no Referer carries it
/// to other sites, and no cache keeps the page.
pub async fn get_html() -> impl IntoResponse {
    (
        [
            (REFERRER_POLICY, "no-referrer"),
            (CACHE_CONTROL, "no-store"),
        ],
        Html(include_str!("../static/index.html")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rooms::AllRooms;
    use axum::http::HeaderValue;
    use std::sync::Mutex;

    const SECRET: &str = "test-room-secret-0123456789abcdefghij";

    fn setup() -> (SharedState, Arc<Secret>) {
        let state: SharedState = Arc::new(Mutex::new(AllRooms(HashMap::new())));
        let secret = Arc::new(Secret::new(SECRET.to_owned()).unwrap());
        (state, secret)
    }

    fn headers(authorization: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(value) = authorization {
            headers.insert(AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    async fn create(state: &SharedState, secret: &Arc<Secret>, auth: Option<&str>) -> StatusCode {
        match create_room(
            State(Arc::clone(state)),
            Extension(Arc::clone(secret)),
            headers(auth),
        )
        .await
        {
            Ok(_) => StatusCode::OK,
            Err(status) => status,
        }
    }

    fn rooms(state: &SharedState) -> usize {
        state.lock().unwrap().0.len()
    }

    async fn close(state: &SharedState, room: &str, auth: Option<&str>) -> StatusCode {
        close_room(
            State(Arc::clone(state)),
            Path(room.to_owned()),
            headers(auth),
        )
        .await
    }

    /// A room made as the streamer makes it: its id, and its host's Authorization.
    async fn made(state: &SharedState, secret: &Arc<Secret>) -> (String, String) {
        let auth = headers(Some(&format!("Bearer {SECRET}")));
        let made = create_room(
            State(Arc::clone(state)),
            Extension(Arc::clone(secret)),
            auth,
        )
        .await;
        let CreateRoomResponse {
            room_id,
            host_token,
        } = made.unwrap().0;
        (room_id, format!("Bearer {host_token}"))
    }

    #[tokio::test]
    async fn test_only_the_host_of_a_room_closes_it() {
        let (state, secret) = setup();
        let (room, owner) = made(&state, &secret).await;
        let (other, other_owner) = made(&state, &secret).await;
        let (sender, mut viewer) = tokio::sync::mpsc::channel(1);
        let add = |guard: &mut AllRooms| {
            let room = guard.0.get_mut(&room).unwrap();
            room.viewers.insert(common::ViewerId(0), sender);
        };
        add(&mut state.lock().unwrap());

        // Not even who may create rooms, or the host of another
        let creator = format!("Bearer {SECRET}");
        for auth in [
            None,
            Some(""),
            Some("Bearer "),
            Some(&*creator),
            Some(&*other_owner),
        ] {
            assert_eq!(close(&state, &room, auth).await, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(rooms(&state), 2);
        assert!(viewer.try_recv().is_err(), "nothing was said");

        let ended = close(&state, &room, Some(&owner)).await;
        assert_eq!(ended, StatusCode::NO_CONTENT);
        assert_eq!(viewer.try_recv(), Ok(common::ServerToViewer::RoomClosed));
        let left: Vec<String> = state.lock().unwrap().0.keys().cloned().collect();
        assert_eq!(left, [other]);
        let again = close(&state, &room, Some(&owner)).await;
        assert_eq!(again, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_a_closed_room_leaves_its_place() {
        let (state, secret) = setup();
        for _ in 0..3 * MAX_ROOMS {
            let (room, owner) = made(&state, &secret).await;
            close(&state, &room, Some(&owner)).await;
        }
        let auth = format!("Bearer {SECRET}");
        for _ in 0..MAX_ROOMS {
            assert_eq!(create(&state, &secret, Some(&auth)).await, StatusCode::OK);
        }
        let full = create(&state, &secret, Some(&auth)).await;
        assert_eq!(full, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn test_viewer_page_headers() {
        let response = get_html().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(headers[REFERRER_POLICY], "no-referrer");
        assert_eq!(headers[CACHE_CONTROL], "no-store");
        assert!(
            headers[axum::http::header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
    }

    #[tokio::test]
    async fn test_create_room_accepts_the_secret() {
        let (state, secret) = setup();
        let auth = format!("Bearer {SECRET}");
        assert_eq!(create(&state, &secret, Some(&auth)).await, StatusCode::OK);
        assert_eq!(rooms(&state), 1);
    }

    #[tokio::test]
    async fn test_create_room_refuses_without_the_secret() {
        let (state, secret) = setup();
        let wrong = format!("Bearer {SECRET}x");
        let lowercase = format!("bearer {SECRET}");
        let no_scheme = SECRET.to_owned();
        for auth in [
            None,
            Some(""),
            Some("Bearer "),
            Some(wrong.as_str()),
            Some(lowercase.as_str()),
            Some(no_scheme.as_str()),
            Some("Bearer test-room-secret"),
        ] {
            assert_eq!(
                create(&state, &secret, auth).await,
                StatusCode::UNAUTHORIZED,
                "{auth:?}"
            );
        }
        assert_eq!(rooms(&state), 0, "a refused request creates nothing");
    }
}
