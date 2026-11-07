//! Local control panel: shows the room state and the viewer count at http://127.0.0.1:8787.

use axum::{
    Json, Router,
    extract::{Request, State},
    http::{StatusCode, header::HOST},
    middleware::{self, Next},
    response::{Html, Response},
    routing::get,
};
use common::{ServerToHost, ViewerId};
use serde::Serialize;
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

#[derive(Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PanelStatus {
    Creating,
    Live { viewer_link: String, viewers: usize },
    Error { message: String },
}

pub enum Phase {
    Creating,
    Live {
        viewer_link: String,
    },
    // TODO: Used when reconnecting with backoff (connection signal dropped)
    #[allow(dead_code)]
    Error {
        message: String,
    },
}

pub struct Panel {
    pub phase: Phase,
    pub viewers: HashSet<ViewerId>,
}

pub type SharedPanel = Arc<Mutex<Panel>>;

/// Only on this machine: the panel shows the viewer link, which holds the room id.
const PANEL_ADDR: &str = "127.0.0.1:8787";
pub const PANEL_URL: &str = "http://127.0.0.1:8787";

/// The Host values the panel answers. Anything else is refused: a page that points its own
/// domain at 127.0.0.1 (DNS rebinding) sends its domain as Host, and could otherwise read the
/// viewer link from the visitor's browser. No CORS headers are sent either.
const ALLOWED_HOSTS: [&str; 2] = ["127.0.0.1:8787", "localhost:8787"];

fn host_allowed(request: &Request) -> bool {
    request
        .headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| ALLOWED_HOSTS.iter().any(|a| a.eq_ignore_ascii_case(h)))
}

async fn only_local_host(request: Request, next: Next) -> Result<Response, StatusCode> {
    if !host_allowed(&request) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(request).await)
}

fn panel_router(panel: SharedPanel) -> Router {
    Router::new()
        .route("/api/status", get(panel_status))
        .route("/", get(panel_page))
        .layer(middleware::from_fn(only_local_host))
        .with_state(panel)
}

pub async fn run_panel(panel: SharedPanel) {
    let app = panel_router(panel);

    let listener = match tokio::net::TcpListener::bind(PANEL_ADDR).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Error: could not bind the port: {e}");
            return;
        }
    };

    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("Error in axum::serve: {e}");
    }
}

async fn panel_status(State(panel): State<SharedPanel>) -> Json<PanelStatus> {
    let guard = panel.lock().unwrap();
    match &guard.phase {
        Phase::Creating => Json(PanelStatus::Creating),
        Phase::Live { viewer_link } => Json(PanelStatus::Live {
            viewer_link: viewer_link.clone(),
            viewers: guard.viewers.len(),
        }),
        Phase::Error { message } => Json(PanelStatus::Error {
            message: message.clone(),
        }),
    }
}

async fn panel_page() -> Html<&'static str> {
    Html(include_str!("../static/control.html"))
}

pub fn apply_server_message(panel: &mut Panel, msg: ServerToHost) {
    match msg {
        ServerToHost::ViewerJoined { viewer_id } => {
            panel.viewers.insert(viewer_id);
        }
        ServerToHost::ViewerLeft { viewer_id } => {
            panel.viewers.remove(&viewer_id);
        }
        ServerToHost::SignalFromViewer { .. } => {}
        ServerToHost::ViewerList { viewers } => panel.viewers = viewers.into_iter().collect(),
        // Arrives as a WebSocket close frame, not as this message
        ServerToHost::RoomExpired => {}
        // Credentials for the sessions, nothing to show
        ServerToHost::IceServers { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    async fn get_with_host(host: Option<&str>, path: &str) -> Response {
        let panel: SharedPanel = Arc::new(Mutex::new(Panel {
            phase: Phase::Live {
                viewer_link: "https://203.0.113.7/room/room-abc".to_string(),
            },
            viewers: HashSet::new(),
        }));
        let mut request = Request::get(path);
        if let Some(host) = host {
            request = request.header(HOST, host);
        }
        panel_router(panel)
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn test_panel_answers_only_its_local_host() {
        for host in ["127.0.0.1:8787", "localhost:8787", "LOCALHOST:8787"] {
            for path in ["/", "/api/status"] {
                let response = get_with_host(Some(host), path).await;
                assert_eq!(response.status(), StatusCode::OK, "{host} {path}");
                assert!(
                    !response
                        .headers()
                        .contains_key("access-control-allow-origin"),
                    "no CORS"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_panel_refuses_a_dns_rebinding_host() {
        for host in [
            Some("attacker.example:8787"),
            Some("attacker.example"),
            Some("127.0.0.1"),
            Some("127.0.0.1:8788"),
            Some("0.0.0.0:8787"),
            Some("[::1]:8787"),
            None,
        ] {
            let response = get_with_host(host, "/api/status").await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{host:?}");
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            assert!(
                !String::from_utf8_lossy(&body).contains("room-abc"),
                "the link must not leak"
            );
        }
    }

    fn new_test_panel() -> Panel {
        Panel {
            phase: Phase::Creating,
            viewers: HashSet::new(),
        }
    }

    #[test]
    fn test_apply_server_message_viewer_joined() {
        let mut panel = new_test_panel();

        // 1. Insert the first viewer
        apply_server_message(
            &mut panel,
            ServerToHost::ViewerJoined {
                viewer_id: ViewerId(1),
            },
        );
        assert_eq!(panel.viewers.len(), 1);
        assert!(panel.viewers.contains(&ViewerId(1)));

        // 2. Insert a second, different viewer
        apply_server_message(
            &mut panel,
            ServerToHost::ViewerJoined {
                viewer_id: ViewerId(2),
            },
        );
        assert_eq!(panel.viewers.len(), 2);
        assert!(panel.viewers.contains(&ViewerId(1)));
        assert!(panel.viewers.contains(&ViewerId(2)));

        // 3. Insert an existing viewer again (set behavior)
        apply_server_message(
            &mut panel,
            ServerToHost::ViewerJoined {
                viewer_id: ViewerId(1),
            },
        );
        assert_eq!(panel.viewers.len(), 2);
    }

    #[test]
    fn test_apply_server_message_viewer_left() {
        let mut panel = new_test_panel();
        panel.viewers.insert(ViewerId(1));
        panel.viewers.insert(ViewerId(2));

        // 1. Remove an existing viewer
        apply_server_message(
            &mut panel,
            ServerToHost::ViewerLeft {
                viewer_id: ViewerId(1),
            },
        );
        assert_eq!(panel.viewers.len(), 1);
        assert!(!panel.viewers.contains(&ViewerId(1)));
        assert!(panel.viewers.contains(&ViewerId(2)));

        // 2. Remove a viewer that was not there (must not panic)
        apply_server_message(
            &mut panel,
            ServerToHost::ViewerLeft {
                viewer_id: ViewerId(99),
            },
        );
        assert_eq!(panel.viewers.len(), 1);
        assert!(panel.viewers.contains(&ViewerId(2)));
    }

    #[test]
    fn test_apply_server_message_viewer_list() {
        let mut panel = new_test_panel();
        panel.viewers.insert(ViewerId(99)); // previous viewer

        // 1. ViewerList fully replaces the previous viewers
        apply_server_message(
            &mut panel,
            ServerToHost::ViewerList {
                viewers: vec![ViewerId(1), ViewerId(2), ViewerId(3)],
            },
        );
        let expected: HashSet<ViewerId> = [ViewerId(1), ViewerId(2), ViewerId(3)]
            .into_iter()
            .collect();
        assert_eq!(panel.viewers, expected);

        // 2. An empty ViewerList clears the panel viewers
        apply_server_message(&mut panel, ServerToHost::ViewerList { viewers: vec![] });
        assert!(panel.viewers.is_empty());
    }

    #[test]
    fn test_apply_server_message_signal_from_viewer_is_ignored() {
        let mut panel = new_test_panel();
        panel.viewers.insert(ViewerId(1));

        // SignalFromViewer must not change the panel viewers
        apply_server_message(
            &mut panel,
            ServerToHost::SignalFromViewer {
                from: ViewerId(1),
                message: common::SignalMessage::Offer {
                    sdp: "v=0...".to_string(),
                },
            },
        );

        assert_eq!(panel.viewers.len(), 1);
        assert!(panel.viewers.contains(&ViewerId(1)));
    }

    fn shared_panel(phase: Phase, viewers: &[ViewerId]) -> SharedPanel {
        Arc::new(Mutex::new(Panel {
            phase,
            viewers: viewers.iter().copied().collect(),
        }))
    }

    async fn status_json(panel: SharedPanel) -> serde_json::Value {
        let Json(status) = panel_status(State(panel)).await;
        serde_json::to_value(status).expect("status should serialize")
    }

    #[tokio::test]
    async fn test_panel_status_creating() {
        let panel = shared_panel(Phase::Creating, &[ViewerId(1)]);

        assert_eq!(
            status_json(panel).await,
            serde_json::json!({ "state": "creating" })
        );
    }

    #[tokio::test]
    async fn test_panel_status_live_counts_viewers() {
        let panel = shared_panel(
            Phase::Live {
                viewer_link: "http://127.0.0.1:3000/room/abc".to_string(),
            },
            &[ViewerId(1), ViewerId(2)],
        );

        assert_eq!(
            status_json(panel).await,
            serde_json::json!({
                "state": "live",
                "viewerLink": "http://127.0.0.1:3000/room/abc",
                "viewers": 2
            })
        );
    }

    #[tokio::test]
    async fn test_panel_status_error() {
        let panel = shared_panel(
            Phase::Error {
                message: "boom".to_string(),
            },
            &[],
        );

        assert_eq!(
            status_json(panel).await,
            serde_json::json!({ "state": "error", "message": "boom" })
        );
    }
}
