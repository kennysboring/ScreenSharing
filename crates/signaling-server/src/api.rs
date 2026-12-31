//! Plain HTTP routes: health check, creating and closing a room, and the viewer page.

use crate::{
    guard::{Guard, Place},
    host::{extract_token, host_token_matches},
    relay::Relay,
    rooms::{self, Room, SharedState},
};
use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, Request, State},
    http::{
        HeaderMap, StatusCode,
        header::{
            ACCEPT_ENCODING, AUTHORIZATION, CACHE_CONTROL, CONTENT_ENCODING, REFERRER_POLICY, VARY,
        },
    },
    middleware::Next,
    response::{Html, IntoResponse, Response},
};
use common::{CreateRoomResponse, secret::Secret};
use std::{
    net::SocketAddr,
    sync::{Arc, LazyLock},
};
use uuid::Uuid;

/// Before every route: nothing for a blocked address (a connection from before the block may still be
/// open), nor for one that asks too much.
pub async fn check_client(
    State(guard): State<Arc<Guard>>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if guard.is_blocked(from.ip()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !guard.may_ask(from.ip()) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    next.run(request).await
}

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

/// Creates a room, only for a client that sends the room secret. Whatever the limit, the answer is the
/// 503 of a full server: programs of today know no other.
pub async fn create_room(
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    State(state): State<SharedState>,
    Extension(guard): Extension<Arc<Guard>>,
    Extension(relay): Extension<Arc<Relay>>,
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
        let mut rooms = state.lock().unwrap();
        // Asked with the rooms held, as the administrator's orders are: none comes in between
        if guard.is_blocked(from.ip()) {
            return Err(StatusCode::FORBIDDEN);
        }
        let limits = &guard.limits;
        if rooms.0.len() >= limits.rooms
            || rooms.made_from(Place::of(from.ip())) >= limits.rooms_per_ip
            // Last: what is refused above takes nothing from it
            || !guard.may_make_room(from.ip())
        {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let mut room = Room::new(guard.next_number(), from.ip(), host_token);
        room.relay = relay.made(room.number, from.ip());
        rooms.0.insert(room_id, room);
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
pub async fn get_html(
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    Extension(guard): Extension<Arc<Guard>>,
    headers: HeaderMap,
) -> Response {
    let compressed = takes_gzip(&headers);
    if !guard.may_get_page(from.ip(), compressed) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "muitas visitas deste endereço, tente de novo em um minuto",
        )
            .into_response();
    }
    let headers = [
        (REFERRER_POLICY, "no-referrer"),
        (CACHE_CONTROL, "no-store"),
        (VARY, "accept-encoding"),
    ];
    if compressed {
        let page = Html(PAGE_GZIP.as_slice());
        (headers, [(CONTENT_ENCODING, "gzip")], page).into_response()
    } else {
        (headers, Html(PAGE)).into_response()
    }
}

const PAGE: &str = include_str!("../static/index.html");

/// Compressed once: a third of the traffic of every visit.
static PAGE_GZIP: LazyLock<Vec<u8>> = LazyLock::new(|| {
    use std::io::Write;
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    // Writing to memory does not fail
    let _ = gzip.write_all(PAGE.as_bytes());
    gzip.finish().unwrap_or_default()
});

/// Whether the client takes gzip (RFC 9110, 12.5.3), as every browser does.
fn takes_gzip(headers: &HeaderMap) -> bool {
    let mut all = headers.get_all(ACCEPT_ENCODING).iter();
    all.any(|value| {
        value.to_str().unwrap_or_default().split(',').any(|coding| {
            let (name, weight) = coding.split_once(';').unwrap_or((coding, ""));
            let refused = weight
                .trim()
                .strip_prefix("q=")
                .is_some_and(|q| q.trim().parse::<f32>().map_or(true, |q| q <= 0.0));
            name.trim().eq_ignore_ascii_case("gzip") && !refused
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        guard::Limits,
        rooms::{AllRooms, Viewer},
    };
    use axum::http::HeaderValue;
    use std::{collections::HashMap, net::IpAddr, sync::Mutex, time::Duration};

    const SECRET: &str = "test-room-secret-0123456789abcdefghij";

    /// The client `n`, each its own address.
    fn client(n: u32) -> ConnectInfo<SocketAddr> {
        let ip = std::net::Ipv4Addr::from(0xc000_0200 + n);
        ConnectInfo((ip, 50_000).into())
    }

    fn guard() -> Arc<Guard> {
        Arc::new(Guard::new(Limits::default(), Duration::from_secs(3600)))
    }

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
        create_from(1, &guard(), state, secret, auth).await
    }

    async fn create_from(
        n: u32,
        guard: &Arc<Guard>,
        state: &SharedState,
        secret: &Arc<Secret>,
        auth: Option<&str>,
    ) -> StatusCode {
        match create_room(
            client(n),
            State(Arc::clone(state)),
            Extension(Arc::clone(guard)),
            Extension(Arc::new(Relay::none())),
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
            client(1),
            State(Arc::clone(state)),
            Extension(guard()),
            Extension(Arc::new(Relay::none())),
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
            let viewer = Viewer {
                sender,
                ip: IpAddr::from([192, 0, 2, 9]),
                call: None,
            };
            room.viewers.insert(common::ViewerId(0), viewer);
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
        for _ in 0..90 {
            let (room, owner) = made(&state, &secret).await;
            close(&state, &room, Some(&owner)).await;
        }
        let auth = format!("Bearer {SECRET}");
        let guard = guard();
        for n in 0..30 {
            let made = create_from(n, &guard, &state, &secret, Some(&auth)).await;
            assert_eq!(made, StatusCode::OK);
        }
        let full = create_from(30, &guard, &state, &secret, Some(&auth)).await;
        assert_eq!(full, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn test_viewer_page_headers() {
        let response = get_html(client(1), Extension(guard()), HeaderMap::new()).await;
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
    async fn test_the_page_is_compressed_for_who_takes_it() {
        use std::io::Read;
        let cases = [
            ("gzip, deflate, br, zstd", true),
            ("br;q=1.0, GZIP;q=0.5", true),
            ("br", false),
            ("gzip;q=0", false),
            ("", false),
        ];
        for (accepted, compressed) in cases {
            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT_ENCODING, HeaderValue::from_static(accepted));
            let page = get_html(client(1), Extension(guard()), headers).await;
            assert_eq!(page.status(), StatusCode::OK);
            assert_eq!(page.headers()[VARY], "accept-encoding");
            assert_eq!(page.headers()[CACHE_CONTROL], "no-store");
            let coding = page.headers().get(CONTENT_ENCODING);
            assert_eq!(
                coding.is_some_and(|c| c == "gzip"),
                compressed,
                "{accepted}"
            );
            let body = axum::body::to_bytes(page.into_body(), 1 << 20)
                .await
                .unwrap();
            if compressed {
                assert!(
                    body.len() * 3 < PAGE.len(),
                    "{} of {}",
                    body.len(),
                    PAGE.len()
                );
                let mut whole = String::new();
                let mut gzip = flate2::read::GzDecoder::new(&body[..]);
                gzip.read_to_string(&mut whole).unwrap();
                assert_eq!(whole, PAGE);
            } else {
                assert_eq!(body, PAGE.as_bytes());
            }
        }
    }

    #[tokio::test]
    async fn test_one_address_has_3_rooms_and_the_others_theirs() {
        let (state, secret) = setup();
        let guard = guard();
        let auth = format!("Bearer {SECRET}");
        for (n, expected) in [(1, StatusCode::OK), (2, StatusCode::OK)] {
            for _ in 0..3 {
                let made = create_from(n, &guard, &state, &secret, Some(&auth)).await;
                assert_eq!(made, expected);
            }
            // Refused however often, without a word to the others
            for _ in 0..50 {
                let more = create_from(n, &guard, &state, &secret, Some(&auth)).await;
                assert_eq!(more, StatusCode::SERVICE_UNAVAILABLE);
            }
        }
        assert_eq!(rooms(&state), 6);
        let numbers: std::collections::HashSet<u32> = state
            .lock()
            .unwrap()
            .0
            .values()
            .map(|room| room.number)
            .collect();
        assert_eq!(numbers.len(), 6, "each its own");
    }

    /// Blocked just after its request came in, before the room was made.
    #[tokio::test]
    async fn test_a_blocked_address_makes_no_room() {
        let (state, secret) = setup();
        let guard = guard();
        let block = crate::guard::Block {
            place: Place::of(client(1).0.ip()),
            until: crate::guard::unix_now() + 60,
            reason: String::new(),
        };
        guard.block(block).unwrap();
        let auth = format!("Bearer {SECRET}");
        for (n, expected) in [(1, StatusCode::FORBIDDEN), (2, StatusCode::OK)] {
            let made = create_from(n, &guard, &state, &secret, Some(&auth)).await;
            assert_eq!(made, expected);
        }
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
