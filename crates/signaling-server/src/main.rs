mod api;
mod host;
mod limits;
mod rooms;
mod tls;
mod turn;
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
    // Optional: without TURN the clients use STUN only. Never printed.
    let turn: turn::SharedTurn = match turn::TurnConfig::from_env() {
        Ok(turn) => Arc::new(turn),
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
        .layer(Extension(turn))
        .with_state(mutex);

    let tls_paths = match tls::tls_paths(
        std::env::var_os(tls::TLS_CERT_ENV).as_deref(),
        std::env::var_os(tls::TLS_KEY_ENV).as_deref(),
    ) {
        Ok(paths) => paths,
        Err(e) => {
            eprintln!("signaling-server: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let result = match tls_paths {
        Some(paths) => {
            let webroot = std::env::var_os(tls::ACME_WEBROOT_ENV).map(std::path::PathBuf::from);
            serve_https(app, paths, webroot).await
        }
        None => serve_plain(app).await,
    };
    if let Err(e) = result {
        eprintln!("signaling-server: {e}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

/// A listener on `addr` for axum-server.
fn listen(addr: &str) -> Result<std::net::TcpListener, String> {
    std::net::TcpListener::bind(addr)
        .and_then(|l| l.set_nonblocking(true).map(|()| l))
        .map_err(|e| format!("listening on {addr}: {e}"))
}

fn limit() -> limits::IpLimit {
    limits::IpLimit::new(limits::MAX_CONNECTIONS_PER_IP)
}

/// Without a certificate: plain HTTP on port 3000 (local use; the streamer refuses to send its
/// secrets in the clear to a public address).
async fn serve_plain(app: Router) -> Result<(), String> {
    limits::plain_server(
        listen("0.0.0.0:3000")?,
        limit(),
        limits::HEADER_READ_TIMEOUT,
    )
    .map_err(|e| e.to_string())?
    .serve(app.into_make_service())
    .await
    .map_err(|e| e.to_string())
}

/// With a certificate: HTTPS on 443, reloaded on SIGHUP, and the ACME http-01 challenge on
/// port 80 when a webroot is set (nothing else is served there).
async fn serve_https(
    app: Router,
    paths: tls::TlsPaths,
    webroot: Option<std::path::PathBuf>,
) -> Result<(), String> {
    let config =
        axum_server::tls_rustls::RustlsConfig::from_config(tls::load_server_config(&paths)?);
    let https = tls::https_server(
        listen("0.0.0.0:443")?,
        config.clone(),
        limit(),
        limits::HEADER_READ_TIMEOUT,
    )
    .map_err(|e| e.to_string())?;
    tokio::spawn(tls::reload_on_sighup(config, paths));
    let acme = match webroot {
        Some(webroot) => Some(
            limits::plain_server(listen("0.0.0.0:80")?, limit(), limits::HEADER_READ_TIMEOUT)
                .map_err(|e| e.to_string())?
                .serve(tls::acme_router(webroot).into_make_service()),
        ),
        None => {
            eprintln!(
                "signaling-server: no {}: port 80 stays closed, renew the certificate another \
                 way",
                tls::ACME_WEBROOT_ENV
            );
            None
        }
    };
    let https = https.serve(app.into_make_service());
    let result = match acme {
        Some(acme) => tokio::select! {
            r = https => r,
            r = acme => r,
        },
        None => https.await,
    };
    result.map_err(|e| e.to_string())
}
