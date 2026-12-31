mod admin;
mod api;
mod config;
mod guard;
mod host;
mod keepalive;
mod limits;
mod record;
mod relay;
mod relay_meter;
mod rooms;
mod shutdown;
mod tls;
mod turn;
mod viewer;

#[cfg(test)]
mod tests;

use admin::Admin;
use api::Entry;
use axum::{
    Extension, Router,
    routing::{delete, get, post},
};
use common::stop::StopSignals;
use config::Config;
use guard::Guard;
use record::Record;
use relay::Relay;
use rooms::{AllRooms, SharedState, sweep_expired_rooms};
use shutdown::{DRAIN_TIMEOUT, Shutdown};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(("admin", order)) = args
        .split_first()
        .map(|(first, rest)| (first.as_str(), rest))
    {
        return match admin::command(order).await {
            Ok(text) => {
                println!("{text}");
                std::process::ExitCode::SUCCESS
            }
            Err(why) => {
                eprintln!("{why}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    // Part of coturn's service: it only reads that one's log
    if let Some(("relay-meter", rest)) = args
        .split_first()
        .map(|(first, rest)| (first.as_str(), rest))
    {
        return match relay_meter::command(rest) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(why) => {
                eprintln!("{why}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    // First, so SIGTERM and SIGINT always stop in order (closing the WebSockets with a reason)
    let mut signals = match StopSignals::install() {
        Ok(signals) => signals,
        Err(e) => {
            eprintln!("signaling-server: cannot handle SIGTERM/SIGINT: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    // Every setting comes from the environment (see config.rs); secrets are never printed
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("signaling-server: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let Config {
        entry,
        turn,
        tls,
        acme_webroot,
        room_max_lifetime,
        http_addr,
        https_addr,
        acme_addr,
        max_connections_per_ip,
        max_connections,
        limits,
        admin_socket,
        blocks_file,
        quotas,
        relay_files,
        record_directory,
        record_max_mb,
    } = config;

    if entry.open {
        eprintln!("signaling-server: OPEN: anybody makes a room, without the secret");
    }
    let mutex: SharedState = Arc::new(Mutex::new(AllRooms(HashMap::new())));
    let guard = Arc::new(match blocks_file {
        Some(file) => Guard::with_file(limits, room_max_lifetime, file),
        None => Guard::new(limits, room_max_lifetime),
    });
    tokio::spawn(sweep_expired_rooms(
        Arc::clone(&mutex),
        Arc::clone(&guard),
        room_max_lifetime,
    ));
    let record = Record::new(record_directory, record_max_mb);
    let relay = Arc::new(Relay::new(turn, quotas, relay_files, record));
    if relay.has_turn() && !relay.counts() {
        eprintln!(
            "signaling-server: no {}: the relay has no quotas",
            config::RELAY_USAGE_ENV
        );
    }
    tokio::spawn(relay::run(Arc::clone(&relay), Arc::clone(&mutex)));
    if let Some(path) = admin_socket {
        let listener = match admin::listen(&path) {
            Ok(listener) => listener,
            Err(e) => {
                eprintln!("signaling-server: {e}");
                return std::process::ExitCode::FAILURE;
            }
        };
        let admin = Admin {
            state: Arc::clone(&mutex),
            guard: Arc::clone(&guard),
            relay: Arc::clone(&relay),
        };
        tokio::spawn(admin::serve(listener, admin));
    }

    let shutdown = Shutdown::new();
    let handle = Handle::new();
    let counting = Arc::clone(&relay);
    let app = routes(Arc::clone(&guard), Arc::new(entry), relay, &shutdown).with_state(mutex);

    // One count shared by every listener: the limit is per client IP, whatever the port
    let limit = limits::IpLimit::new(max_connections_per_ip, max_connections, guard);
    let serving = async {
        match tls {
            Some(paths) => {
                let acme = acme_webroot.map(|webroot| (webroot, acme_addr));
                serve_https(app, paths, https_addr, acme, limit, handle.clone()).await
            }
            None => serve_plain(app, http_addr, limit, handle.clone()).await,
        }
    };
    tokio::pin!(serving);
    let result = tokio::select! {
        result = &mut serving => result,
        name = signals.recv() => {
            eprintln!(
                "signaling-server: {name}: closing {} WebSocket(s) and stopping",
                shutdown.open_sockets()
            );
            shutdown.begin();
            // The listeners stop accepting; open requests get DRAIN_TIMEOUT. The extra second
            // is a backstop: a listener between two accepts can miss the notification
            handle.graceful_shutdown(Some(DRAIN_TIMEOUT));
            tokio::time::timeout(DRAIN_TIMEOUT + Duration::from_secs(1), &mut serving)
                .await
                .unwrap_or(Ok(()))
        }
    };
    if let Err(e) = result {
        eprintln!("signaling-server: {e}");
        return std::process::ExitCode::FAILURE;
    }
    // The listeners stopped: wait for the WebSocket tasks to send their close frames
    if tokio::time::timeout(DRAIN_TIMEOUT, shutdown.sockets_closed())
        .await
        .is_err()
    {
        eprintln!(
            "signaling-server: {} WebSocket(s) still open after {} s, exiting anyway",
            shutdown.open_sockets(),
            DRAIN_TIMEOUT.as_secs()
        );
    }
    counting.stop();
    eprintln!("signaling-server: stopped");
    std::process::ExitCode::SUCCESS
}

/// The server's routes, with what they need but the rooms.
fn routes(
    guard: Arc<Guard>,
    entry: Arc<Entry>,
    relay: Arc<Relay>,
    shutdown: &Shutdown,
) -> Router<SharedState> {
    Router::new()
        .route("/health", get(api::health_check))
        .route("/rooms", post(api::create_room))
        .route("/rooms/{room_id}", delete(api::close_room))
        .route("/room/{room_id}", get(api::get_html))
        .route("/ws/host/{room_id}", get(host::ws_host))
        .route("/ws/viewer/{room_id}", get(viewer::ws_viewer))
        .layer(Extension(entry))
        .layer(Extension(relay))
        .layer(Extension(shutdown.clone()))
        .layer(Extension(keepalive::KeepaliveTiming::default()))
        .layer(Extension(Arc::clone(&guard)))
        .layer(axum::middleware::from_fn_with_state(
            guard,
            api::check_client,
        ))
}

/// Stops every listener: one per server, all stopped together on SIGTERM/SIGINT.
type Handle = axum_server::Handle<SocketAddr>;

/// A listener on `addr` for axum-server.
fn listen(addr: SocketAddr) -> Result<std::net::TcpListener, String> {
    std::net::TcpListener::bind(addr)
        .and_then(|l| l.set_nonblocking(true).map(|()| l))
        .map_err(|e| format!("listening on {addr}: {e}"))
}

/// Without a certificate: plain HTTP (local use; the streamer refuses to send its secrets in
/// the clear to a public address).
async fn serve_plain(
    app: Router,
    addr: SocketAddr,
    limit: limits::IpLimit,
    handle: Handle,
) -> Result<(), String> {
    eprintln!("signaling-server: HTTP on {addr}");
    limits::plain_server(listen(addr)?, limit, limits::HEADER_READ_TIMEOUT)
        .map_err(|e| e.to_string())?
        .handle(handle)
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .map_err(|e| e.to_string())
}

/// With a certificate: HTTPS on `addr`, reloaded on SIGHUP, and the ACME http-01 challenge on
/// its own address when a webroot is set (nothing else is served there).
async fn serve_https(
    app: Router,
    paths: tls::TlsPaths,
    addr: SocketAddr,
    acme: Option<(PathBuf, SocketAddr)>,
    limit: limits::IpLimit,
    handle: Handle,
) -> Result<(), String> {
    let config =
        axum_server::tls_rustls::RustlsConfig::from_config(tls::load_server_config(&paths)?);
    let https = tls::https_server(
        listen(addr)?,
        config.clone(),
        limit.clone(),
        limits::HEADER_READ_TIMEOUT,
    )
    .map_err(|e| e.to_string())?
    .handle(handle.clone());
    eprintln!("signaling-server: HTTPS on {addr}");
    tokio::spawn(tls::reload_on_sighup(config, paths));
    let acme = match acme {
        Some((webroot, acme_addr)) => {
            let server =
                limits::plain_server(listen(acme_addr)?, limit, limits::HEADER_READ_TIMEOUT)
                    .map_err(|e| e.to_string())?;
            eprintln!("signaling-server: ACME challenge on {acme_addr}");
            Some(
                server
                    .handle(handle)
                    .serve(tls::acme_router(webroot).into_make_service()),
            )
        }
        None => {
            eprintln!(
                "signaling-server: no {}: the ACME address stays closed, renew the certificate \
                 another way",
                tls::ACME_WEBROOT_ENV
            );
            None
        }
    };
    let https = https.serve(app.into_make_service_with_connect_info::<SocketAddr>());
    let result = match acme {
        Some(acme) => tokio::select! {
            r = https => r,
            r = acme => r,
        },
        None => https.await,
    };
    result.map_err(|e| e.to_string())
}
