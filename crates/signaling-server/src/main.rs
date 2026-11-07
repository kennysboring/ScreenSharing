mod api;
mod host;
mod limits;
mod rooms;
mod viewer;

use axum::{
    Extension, Router,
    routing::{get, post},
};
use rooms::{AllRooms, SharedState, sweep_expired_rooms};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    // Required: without it anyone could create rooms. Never printed.
    let room_secret = match common::secret::from_env() {
        Ok(secret) => Arc::new(secret),
        Err(e) => {
            eprintln!("signaling-server: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let max_lifetime =
        match rooms::room_max_lifetime(std::env::var_os(rooms::ROOM_MAX_LIFETIME_ENV).as_deref()) {
            Ok(lifetime) => lifetime,
            Err(e) => {
                eprintln!("signaling-server: {e}");
                return std::process::ExitCode::FAILURE;
            }
        };
    let mutex: SharedState = Arc::new(Mutex::new(AllRooms(HashMap::new())));

    tokio::spawn(sweep_expired_rooms(Arc::clone(&mutex), max_lifetime));

    let app = Router::new()
        .route("/health", get(api::health_check))
        .route("/rooms", post(api::create_room))
        .route("/room/{room_id}", get(api::get_html))
        .route("/ws/host/{room_id}", get(host::ws_host))
        .route("/ws/viewer/{room_id}", get(viewer::ws_viewer))
        .layer(Extension(room_secret))
        .with_state(mutex);

    let listener = match std::net::TcpListener::bind("0.0.0.0:3000")
        .and_then(|l| l.set_nonblocking(true).map(|()| l))
    {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("signaling-server: listening on 0.0.0.0:3000: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let server = match limits::plain_server(
        listener,
        limits::IpLimit::new(limits::MAX_CONNECTIONS_PER_IP),
        limits::HEADER_READ_TIMEOUT,
    ) {
        Ok(server) => server,
        Err(e) => {
            eprintln!("signaling-server: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    if let Err(e) = server.serve(app.into_make_service()).await {
        eprintln!("signaling-server: {e}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
