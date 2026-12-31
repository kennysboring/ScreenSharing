//! Local control panel at http://127.0.0.1:8787, or another port if that one is taken: shows the
//! transmission and who watches, switches the programs whose sound goes into it and, with
//! `--panel`, starts and stops it (see `desk`). Its texts are the page's: from here it gets codes.
//!
//! Other users of this PC can connect here too: only the connections of the user that runs this are
//! let in (see `connection_owner`), and nothing of the others' is read.
//!
//! Every web page open on this PC can send requests here, so all of them need a loopback
//! connection, our Host (see [`Address`]) and, if they say it, our Origin; those that change
//! something need the Origin, and a token that is new in every run and only our page has.

use crate::{
    connection_owner::{OnlyThisUser, Peer},
    desk::{Act, Choice, Remote},
    mode::Mode,
    trouble::Kind,
};
use axum::{
    Json, Router,
    extract::{
        ConnectInfo, DefaultBodyLimit, FromRequest, Request, State,
        ws::{WebSocket, WebSocketUpgrade},
    },
    http::{
        HeaderMap, HeaderName, Method, StatusCode,
        header::{
            CACHE_CONTROL, CONTENT_SECURITY_POLICY, HOST, ORIGIN, REFERRER_POLICY,
            X_CONTENT_TYPE_OPTIONS,
        },
    },
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use common::secret::ct_eq;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::net::TcpListener;

/// What the page shows. The sound is asked for apart.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    #[serde(flatten)]
    state: Shown,
    /// To be said back with an order (see `desk`)
    turn: u64,
    /// What transmissions are started with. `None` from the terminal: the page only shows
    desk: Option<DeskView>,
}

#[derive(Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Shown {
    Idle {
        /// The server did not say that the last room is closed
        room_left: bool,
    },
    Starting {
        step: Step,
    },
    Live {
        viewer_link: String,
        viewers: usize,
        seconds: u64,
        /// For how long the program has been trying to get back to the server
        away_seconds: Option<u64>,
        /// How many times the link was replaced by the one here
        link_changes: u32,
        /// And nobody copied it since
        link_is_new: bool,
        switching: Switching,
    },
    Stopping,
    Ended {
        kind: Kind,
        detail: String,
    },
    Closing,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeskView {
    mode: &'static str,
    /// `None`: this build has no sound
    sound: Option<bool>,
    test: bool,
}

/// Another screen while it transmits (see `transmission::switching`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Switching {
    #[default]
    No,
    /// The system's dialog is open, and the screen of before on the air
    Choosing,
    /// From the one to the other: the picture stands still for a moment
    Changing,
    /// The dialog did not work: the screen of before goes on
    Failed,
}

/// What a start is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Step {
    /// The person is choosing, or the remembered one is being restored
    Screen,
    Image,
    Link,
}

#[derive(Debug)]
pub enum Phase {
    Idle {
        room_left: bool,
    },
    Starting(Step),
    Live {
        viewer_link: String,
        since: Instant,
    },
    Stopping,
    /// The transmission ended on its own, or did not start
    Ended {
        kind: Kind,
        /// Already without secrets (see `Trouble::for_panel`)
        detail: String,
    },
    /// The program is
    Closing,
}

/// What the panel starts transmissions with.
#[derive(Debug)]
pub struct AtDesk {
    pub choice: Choice,
    pub has_sound: bool,
    /// The test video goes in the screen's place
    pub test: bool,
}

pub struct Panel {
    pub phase: Phase,
    /// Who watches now, with or without the server
    pub viewers: usize,
    /// Since when there is no server
    away_since: Option<Instant>,
    pub link_changes: u32,
    /// Of the link copied last
    link_copied: u32,
    /// Whether the transmission has sound to show
    pub sound_on: bool,
    pub switching: Switching,
    /// See `desk`
    pub turn: u64,
    pub desk: Option<AtDesk>,
}

impl Panel {
    pub fn new(phase: Phase) -> Self {
        Self {
            phase,
            viewers: 0,
            away_since: None,
            link_changes: 0,
            link_copied: 0,
            sound_on: true,
            switching: Switching::No,
            turn: 0,
            desk: None,
        }
    }

    pub fn set_away(&mut self, away: bool) {
        self.away_since = away.then(|| self.away_since.unwrap_or_else(Instant::now));
    }

    #[cfg(test)]
    pub fn is_away(&self) -> bool {
        self.away_since.is_some()
    }

    /// Nothing of the last transmission is left.
    pub fn begin(&mut self, step: Step) {
        *self = Self {
            turn: self.turn,
            desk: self.desk.take(),
            sound_on: false,
            ..Self::new(Phase::Starting(step))
        };
    }

    /// Whether another screen can be asked for now.
    pub fn may_switch(&self) -> bool {
        let busy = matches!(self.switching, Switching::Choosing | Switching::Changing);
        !busy && self.desk.as_ref().is_some_and(|desk| !desk.test)
    }

    fn status(&self) -> Status {
        let state = match &self.phase {
            Phase::Idle { room_left } => Shown::Idle {
                room_left: *room_left,
            },
            Phase::Starting(step) => Shown::Starting { step: *step },
            Phase::Live { viewer_link, since } => Shown::Live {
                viewer_link: viewer_link.clone(),
                viewers: self.viewers,
                seconds: since.elapsed().as_secs(),
                away_seconds: self.away_since.map(|since| since.elapsed().as_secs()),
                link_changes: self.link_changes,
                link_is_new: self.link_changes > self.link_copied,
                switching: self.switching,
            },
            Phase::Stopping => Shown::Stopping,
            Phase::Ended { kind, detail } => Shown::Ended {
                kind: *kind,
                detail: detail.clone(),
            },
            Phase::Closing => Shown::Closing,
        };
        Status {
            state,
            turn: self.turn,
            desk: self.desk.as_ref().map(|desk| DeskView {
                mode: desk.choice.mode.option(),
                sound: desk.has_sound.then_some(desk.choice.sound),
                test: desk.test,
            }),
        }
    }
}

pub type SharedPanel = Arc<Mutex<Panel>>;

/// The pages that show the panel now. Each keeps a WebSocket open for as long as it is there: a
/// browser slows down what a tab in the background asks for, or freezes it, but the connection
/// stays, and ends with the tab. Not the questions alone, then, though they count too.
#[derive(Clone)]
pub struct Pages(Arc<Mutex<Seen>>);

struct Seen {
    open: usize,
    last: Instant,
}

impl Pages {
    pub fn new() -> Self {
        let last = Instant::now();
        Self(Arc::new(Mutex::new(Seen { open: 0, last })))
    }

    /// For how long there has been none; `None` with one open.
    pub fn none_for(&self) -> Option<Duration> {
        let seen = self.0.lock().unwrap();
        (seen.open == 0).then(|| seen.last.elapsed())
    }

    fn asked(&self) {
        self.0.lock().unwrap().last = Instant::now();
    }

    /// One more, for as long as what this gives is there.
    pub fn open(&self) -> OpenPage {
        self.0.lock().unwrap().open += 1;
        OpenPage(self.clone())
    }
}

pub struct OpenPage(Pages);

impl Drop for OpenPage {
    fn drop(&mut self) {
        let mut seen = self.0.0.lock().unwrap();
        seen.open -= 1;
        seen.last = Instant::now();
    }
}

/// The panel of a transmission started from the terminal, whose room is not there yet.
pub fn creating() -> SharedPanel {
    Arc::new(Mutex::new(Panel::new(Phase::Starting(Step::Image))))
}

/// The panel that starts transmissions, with nothing started.
pub fn at_desk(has_sound: bool, test: bool) -> SharedPanel {
    let choice = Choice {
        mode: Mode::Balanced,
        sound: has_sound,
    };
    let desk = AtDesk {
        choice,
        has_sound,
        test,
    };
    Arc::new(Mutex::new(Panel {
        desk: Some(desk),
        sound_on: false,
        ..Panel::new(Phase::Idle { room_left: false })
    }))
}

/// The programs' sound, as the panel shows and switches it.
pub trait Sound: Send + Sync {
    fn view(&self) -> SoundView;
    /// Counts at once. It can wait for the disk.
    fn switch(&self, id: &str, switch: Switch) -> Result<(), SwitchError>;
}

/// `None` without `--audio`, or with the test tone.
pub type PanelSound = Option<Arc<dyn Sound>>;

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundView {
    /// There is no sound at all
    pub failure: Option<SoundFailure>,
    /// The stream has no sound though something plays: every program is left out
    pub silent: bool,
    /// What went wrong with the stored choices
    pub store_problem: Option<StoreProblem>,
    pub programs: Vec<ProgramView>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundFailure {
    /// It is being tried again
    pub retrying: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreProblem {
    /// They were not read: the defaults count. Otherwise the last change was not kept
    pub unread: bool,
    pub detail: String,
}

/// A program playing. Its texts are the program's word: never to be shown as HTML.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgramView {
    pub id: String,
    pub name: String,
    /// Its sound goes into the stream now
    pub captured: bool,
    /// Turned on: a browser can be, and be out during a call
    pub on: bool,
    /// Why it is not captured, for the page to say
    pub reason: Option<&'static str>,
    pub can_switch: bool,
    /// A browser's: whether it stays in while it uses the microphone
    pub in_call: Option<bool>,
    /// What to know of it, for the page to say
    pub notes: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    Sound(bool),
    InCall(bool),
}

#[cfg_attr(not(all(feature = "audio", feature = "screen")), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchError {
    NotPlaying,
    /// Nothing lets it in, or it is not a browser to keep in a call
    Never,
}

/// The body of a change of the sound.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SwitchRequest {
    id: String,
    what: What,
    on: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum What {
    Sound,
    InCall,
}

/// The body of an order (see `desk`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrderRequest {
    turn: u64,
    act: ActRequest,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum ActRequest {
    Start { mode: String, sound: bool },
    Stop,
    Screen,
    Home,
    Quit { confirmed: bool },
}

impl ActRequest {
    /// `None`: there is no such mode.
    fn act(&self) -> Option<Act> {
        Some(match self {
            Self::Start { mode, sound } => Act::Start(Choice {
                mode: Mode::from_option(mode)?,
                sound: *sound,
            }),
            Self::Stop => Act::Stop,
            Self::Screen => Act::Screen,
            Self::Home => Act::Home,
            Self::Quit { confirmed } => Act::Quit {
                confirmed: *confirmed,
            },
        })
    }
}

/// The link was copied, after that many changes of it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CopiedRequest {
    changes: u32,
}

/// The panel's usual port. If another program has it (another user's copy, too), the next free one
/// of [`PORTS`], and if none is, any.
pub const PORT: u16 = 8787;
const PORTS: u16 = 10;

/// Where the panel is.
#[derive(Debug, Clone, PartialEq)]
pub struct Address {
    /// The one Host the panel answers. Anything else is refused: a page that points its own
    /// domain at 127.0.0.1 (DNS rebinding) sends its domain as Host, and could otherwise read the
    /// viewer link from the visitor's browser. No CORS headers are sent either.
    host: String,
    /// Typed, it is sent to [`Self::url`], and nothing else is answered there. A browser tries it
    /// on ::1 first, where another user can listen: a page of theirs would be of the same origin
    /// as ours, and read it from this user's own browser.
    other_host: String,
}

impl Address {
    pub fn new(port: u16) -> Self {
        Self {
            host: format!("127.0.0.1:{port}"),
            other_host: format!("localhost:{port}"),
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.host)
    }
}

/// Takes a port for the panel, and says which.
pub async fn listen() -> io::Result<(TcpListener, u16)> {
    let listener = listen_from(PORT).await?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

async fn listen_from(first: u16) -> io::Result<TcpListener> {
    // Only on this machine: the panel shows the viewer link, which holds the room id
    for port in first..first.saturating_add(PORTS) {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {}
            bound => return bound,
        }
    }
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await
}

/// Where the page puts the token. A page of another origin cannot send it without asking first
/// (CORS), and nothing here answers that.
const TOKEN_HEADER: HeaderName = HeaderName::from_static("x-panel-token");
/// More than any change needs.
const MAX_BODY: usize = 4096;

fn from_loopback(request: &Request) -> bool {
    let peer = request.extensions().get::<ConnectInfo<Peer>>();
    peer.is_some_and(|ConnectInfo(Peer(peer))| peer.ip().is_loopback())
}

fn has_host(headers: &HeaderMap, expected: &str) -> bool {
    let mut hosts = headers.get_all(HOST).iter();
    let host = hosts.next().and_then(|h| h.to_str().ok());
    hosts.next().is_none() && host.is_some_and(|host| host.eq_ignore_ascii_case(expected))
}

/// Browsers say the Origin of every change, and not of the page's own reads.
fn origin_allowed(headers: &HeaderMap, method: &Method, address: &Address) -> bool {
    let mut origins = headers.get_all(ORIGIN).iter();
    match (origins.next(), origins.next()) {
        (None, _) => method.is_safe(),
        (Some(origin), None) => origin
            .to_str()
            .ok()
            .and_then(|origin| origin.strip_prefix("http://"))
            .is_some_and(|host| host == address.host),
        _ => false,
    }
}

async fn only_our_page(
    State(address): State<Arc<Address>>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let headers = request.headers();
    if !from_loopback(&request) || !origin_allowed(headers, request.method(), &address) {
        return Err(StatusCode::FORBIDDEN);
    }
    if has_host(headers, &address.other_host)
        && request.method() == Method::GET
        && request.uri() == "/"
    {
        return Ok(Redirect::temporary(&address.url()).into_response());
    }
    if !has_host(headers, &address.host) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(request).await)
}

#[derive(Clone)]
struct Controls {
    panel: SharedPanel,
    sound: PanelSound,
    /// `None`: the terminal commands
    remote: Option<Remote>,
    pages: Pages,
    /// Our own Host
    host: Arc<str>,
    token: Arc<str>,
}

impl Controls {
    /// What our page asks to change. The token is checked before the body is read.
    #[allow(clippy::result_large_err)] // an answer is what it is
    async fn change<T: DeserializeOwned>(&self, request: Request) -> Result<T, Response> {
        let token = request.headers().get(TOKEN_HEADER);
        if !token.is_some_and(|token| ct_eq(token.as_bytes(), self.token.as_bytes())) {
            return Err(StatusCode::FORBIDDEN.into_response());
        }
        let body = Json::<T>::from_request(request, &()).await;
        body.map(|Json(change)| change)
            .map_err(IntoResponse::into_response)
    }
}

fn new_token() -> String {
    format!(
        "{:032x}{:032x}",
        rand::random::<u128>(),
        rand::random::<u128>()
    )
}

fn panel_router(controls: Controls, address: Address) -> Router {
    Router::new()
        .route("/", get(panel_page))
        .route("/api/status", get(panel_status))
        .route("/api/sound", get(sound_view).post(sound_switch))
        .route("/api/order", post(order))
        .route("/api/copied", post(copied))
        .route("/api/here", get(here))
        .with_state(controls)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn_with_state(
            Arc::new(address),
            only_our_page,
        ))
}

/// 204 once it is done or begun, and 409 if it does not apply (any more).
async fn order(State(controls): State<Controls>, request: Request) -> Response {
    let order: OrderRequest = match controls.change(request).await {
        Ok(order) => order,
        Err(refused) => return refused,
    };
    let Some(remote) = controls.remote else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(act) = order.act.act() else {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    };
    let status = match remote.order(order.turn, act).await {
        Some(true) => StatusCode::NO_CONTENT,
        Some(false) => StatusCode::CONFLICT,
        None => StatusCode::SERVICE_UNAVAILABLE,
    };
    status.into_response()
}

/// Every page stops saying that the link changed.
async fn copied(State(controls): State<Controls>, request: Request) -> Response {
    let copied: CopiedRequest = match controls.change(request).await {
        Ok(copied) => copied,
        Err(refused) => return refused,
    };
    let mut panel = controls.panel.lock().unwrap();
    // One that was replaced meanwhile says nothing of the new one
    panel.link_copied = panel
        .link_copied
        .max(copied.changes.min(panel.link_changes));
    StatusCode::NO_CONTENT.into_response()
}

async fn sound_view(State(controls): State<Controls>) -> Json<Option<SoundView>> {
    let on = controls.panel.lock().unwrap().sound_on;
    Json(controls.sound.filter(|_| on).map(|sound| sound.view()))
}

async fn sound_switch(State(controls): State<Controls>, request: Request) -> Response {
    let change: SwitchRequest = match controls.change(request).await {
        Ok(change) => change,
        Err(refused) => return refused,
    };
    let Some(sound) = controls.sound else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let switch = match change.what {
        What::Sound => Switch::Sound(change.on),
        What::InCall => Switch::InCall(change.on),
    };
    // It waits for the disk
    let done = tokio::task::spawn_blocking(move || sound.switch(&change.id, switch)).await;
    let status = match done {
        Ok(Ok(())) => StatusCode::NO_CONTENT,
        Ok(Err(SwitchError::NotPlaying)) => StatusCode::NOT_FOUND,
        Ok(Err(SwitchError::Never)) => StatusCode::CONFLICT,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    status.into_response()
}

/// Serves the panel on what [`listen`] gave. With `remote` it also commands.
pub async fn run_panel(
    listener: TcpListener,
    port: u16,
    panel: SharedPanel,
    sound: PanelSound,
    remote: Option<Remote>,
    pages: Pages,
) {
    let address = Address::new(port);
    let controls = Controls {
        panel,
        sound,
        remote,
        pages,
        host: address.host.as_str().into(),
        token: new_token().into(),
    };
    let app = panel_router(controls, address).into_make_service_with_connect_info::<Peer>();
    if let Err(e) = axum::serve(OnlyThisUser::new(listener), app).await {
        eprintln!("Error in axum::serve: {e}");
    }
}

async fn panel_status(State(controls): State<Controls>) -> Json<Status> {
    controls.pages.asked();
    Json(controls.panel.lock().unwrap().status())
}

/// A page is there until this ends (see [`Pages`]). Nothing is said on it.
async fn here(State(controls): State<Controls>, upgrade: WebSocketUpgrade) -> Response {
    let upgrade = upgrade.max_message_size(MAX_BODY).max_frame_size(MAX_BODY);
    upgrade.on_upgrade(async move |mut socket: WebSocket| {
        let _page = controls.pages.open();
        while let Some(Ok(_)) = socket.recv().await {}
    })
}

/// The page, with the token for its changes. It runs no script but its own, whatever a program
/// calls itself, and no other page can show it in a frame to have it clicked.
async fn panel_page(State(controls): State<Controls>) -> impl IntoResponse {
    let nonce = new_token();
    let page = include_str!("../static/control.html")
        .replace("{{TOKEN}}", &controls.token)
        .replace("{{NAME}}", crate::app::name())
        .replace("{{NONCE}}", &nonce);
    let policy = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; \
         connect-src 'self' ws://{}; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        controls.host
    );
    let headers = [
        (CONTENT_SECURITY_POLICY, policy),
        (CACHE_CONTROL, "no-store".to_owned()),
        (REFERRER_POLICY, "no-referrer".to_owned()),
        (X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
    ];
    (headers, Html(page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    const TOKEN: &str = "the token";
    const OUR_ORIGIN: &str = "http://127.0.0.1:8787";

    /// Remembers what it was asked to switch.
    #[derive(Default)]
    struct FakeSound(Mutex<Vec<(String, Switch)>>);

    impl Sound for FakeSound {
        fn view(&self) -> SoundView {
            SoundView {
                silent: true,
                programs: vec![ProgramView {
                    id: "mpv".to_owned(),
                    name: "<img src=x onerror=alert(1)>".to_owned(),
                    captured: false,
                    on: false,
                    reason: Some("turnedOff"),
                    can_switch: true,
                    in_call: None,
                    notes: vec![],
                }],
                ..Default::default()
            }
        }

        fn switch(&self, id: &str, switch: Switch) -> Result<(), SwitchError> {
            match id {
                "gone" => Err(SwitchError::NotPlaying),
                "discord" => Err(SwitchError::Never),
                _ => {
                    self.0.lock().unwrap().push((id.to_owned(), switch));
                    Ok(())
                }
            }
        }
    }

    fn live_panel() -> SharedPanel {
        Arc::new(Mutex::new(Panel::new(Phase::Live {
            viewer_link: "https://203.0.113.7/room/room-abc".to_string(),
            since: Instant::now(),
        })))
    }

    fn controls(sound: PanelSound) -> Controls {
        Controls {
            panel: live_panel(),
            sound,
            remote: None,
            pages: Pages::new(),
            host: "127.0.0.1:8787".into(),
            token: TOKEN.into(),
        }
    }

    /// Sends `request` from `peer` to a panel with `sound`.
    async fn send(sound: PanelSound, peer: &str, mut request: Request) -> Response {
        let peer = Peer(peer.parse().unwrap());
        request.extensions_mut().insert(ConnectInfo(peer));
        panel_router(controls(sound), Address::new(PORT))
            .oneshot(request)
            .await
            .unwrap()
    }

    async fn get_with_host(host: Option<&str>, path: &str) -> Response {
        let mut request = Request::get(path);
        if let Some(host) = host {
            request = request.header(HOST, host);
        }
        let request = request.body(Body::empty()).unwrap();
        send(None, "127.0.0.1:50000", request).await
    }

    async fn body_of(response: Response) -> String {
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await;
        String::from_utf8(body.unwrap().to_vec()).unwrap()
    }

    /// A change as the page sends it, with these headers instead of its own.
    fn change(host: &str, origin: Option<&str>, token: Option<&str>, body: &str) -> Request {
        let mut request = Request::post("/api/sound")
            .header(HOST, host)
            .header("content-type", "application/json");
        if let Some(origin) = origin {
            request = request.header(ORIGIN, origin);
        }
        if let Some(token) = token {
            request = request.header(TOKEN_HEADER, token);
        }
        request.body(Body::from(body.to_owned())).unwrap()
    }

    const OFF: &str = r#"{"id":"mpv","what":"sound","on":false}"#;
    const LOCAL: &str = "127.0.0.1:50000";

    #[tokio::test]
    async fn test_a_change_from_our_page_is_made() {
        let sound = Arc::new(FakeSound::default());
        let in_call = r#"{"id":"firefox","what":"inCall","on":true}"#;
        for body in [OFF, in_call] {
            let request = change("127.0.0.1:8787", Some(OUR_ORIGIN), Some(TOKEN), body);
            let response = send(Some(sound.clone()), LOCAL, request).await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
        }
        assert_eq!(
            *sound.0.lock().unwrap(),
            [
                ("mpv".to_owned(), Switch::Sound(false)),
                ("firefox".to_owned(), Switch::InCall(true))
            ]
        );
    }

    #[tokio::test]
    async fn test_a_change_with_a_wrong_host_origin_token_or_address_is_refused() {
        let sound = Arc::new(FakeSound::default());
        let us = "127.0.0.1:8787";
        let origin = Some(OUR_ORIGIN);
        let token = Some(TOKEN);
        let mut wrong = vec![
            // DNS rebinding: the page's own domain, everywhere
            change(
                "evil.example:8787",
                Some("http://evil.example:8787"),
                token,
                OFF,
            ),
            change("evil.example:8787", origin, token, OFF),
            change("localhost:8787", Some("http://localhost:8787"), token, OFF),
            change("localhost:8787", origin, token, OFF),
        ];
        for origin in [
            None,
            Some("null"),
            Some(""),
            Some("http://evil.example"),
            Some("https://127.0.0.1:8787"),
            Some("http://127.0.0.1"),
            Some("http://127.0.0.1:8788"),
            Some("http://localhost:8787"),
            Some("http://127.0.0.1:8787.evil.example"),
            Some("127.0.0.1:8787"),
        ] {
            wrong.push(change(us, origin, token, OFF));
        }
        for token in [
            None,
            Some(""),
            Some("the toke"),
            Some("the token "),
            Some("x"),
        ] {
            wrong.push(change(us, origin, token, OFF));
        }
        let mut two = change(us, origin, token, OFF);
        two.headers_mut()
            .append(ORIGIN, "http://evil.example".parse().unwrap());
        wrong.push(two);
        for request in wrong {
            let said = format!("{:?}", request.headers());
            let response = send(Some(sound.clone()), LOCAL, request).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{said}");
        }
        for peer in ["192.0.2.1:50000", "[2001:db8::1]:50000"] {
            let request = change(us, origin, token, OFF);
            let response = send(Some(sound.clone()), peer, request).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{peer}");
        }
        assert!(sound.0.lock().unwrap().is_empty(), "nothing changed");
    }

    #[tokio::test]
    async fn test_a_change_that_cannot_be_made() {
        let long = format!(
            r#"{{"id":"{}","what":"sound","on":true}}"#,
            "a".repeat(MAX_BODY)
        );
        for (body, status) in [
            (r#"{"id":"gone","what":"sound","on":true}"#, 404),
            (r#"{"id":"discord","what":"sound","on":true}"#, 409),
            (r#"{"id":"mpv","what":"volume","on":true}"#, 422),
            (r#"{"id":"mpv","what":"sound","on":true,"x":1}"#, 422),
            ("{", 400),
            (long.as_str(), 413),
        ] {
            let request = change("127.0.0.1:8787", Some(OUR_ORIGIN), Some(TOKEN), body);
            let sound = Arc::new(FakeSound::default());
            let response = send(Some(sound.clone()), LOCAL, request).await;
            assert_eq!(response.status().as_u16(), status);
            assert!(sound.0.lock().unwrap().is_empty());
        }
        // A form of another page has no JSON type, and no sound to switch without --audio
        let mut form = change("127.0.0.1:8787", Some(OUR_ORIGIN), Some(TOKEN), OFF);
        form.headers_mut()
            .insert("content-type", "text/plain".parse().unwrap());
        let response = send(Some(Arc::new(FakeSound::default())), LOCAL, form).await;
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let request = change("127.0.0.1:8787", Some(OUR_ORIGIN), Some(TOKEN), OFF);
        let response = send(None, LOCAL, request).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_another_pages_origin_cannot_read_either() {
        for path in ["/", "/api/status", "/api/sound"] {
            for (origin, status) in [(OUR_ORIGIN, 200), ("http://evil.example", 403)] {
                let request = Request::get(path)
                    .header(HOST, "127.0.0.1:8787")
                    .header(ORIGIN, origin)
                    .body(Body::empty())
                    .unwrap();
                let response = send(None, LOCAL, request).await;
                assert_eq!(response.status().as_u16(), status, "{path} {origin}");
            }
        }
    }

    #[tokio::test]
    async fn test_the_page_has_the_token_and_runs_only_its_own_script() {
        let response = get_with_host(Some("127.0.0.1:8787"), "/").await;
        let header = |name| response.headers()[name].to_str().unwrap().to_owned();
        let policy = header(CONTENT_SECURITY_POLICY);
        assert_eq!(header(CACHE_CONTROL), "no-store");
        let page = body_of(response).await;
        assert!(page.contains(&format!("content=\"{TOKEN}\"")));
        assert!(!page.contains("{{"), "everything filled in");
        let nonce = policy.split("'nonce-").nth(1).unwrap();
        let nonce = nonce.split('\'').next().unwrap();
        assert_eq!(page.matches("<script").count(), 1);
        assert!(page.contains(&format!("<script nonce=\"{nonce}\">")));
        assert!(policy.contains("default-src 'none'"));
        assert!(policy.contains("frame-ancestors 'none'"));
        assert_ne!(new_token(), new_token());
        // Names reach the page as data, and it has no way to make HTML of them
        for html in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(!page.contains(html), "{html}");
        }
    }

    #[tokio::test]
    async fn test_the_sound_is_sent_as_data_and_null_without_it() {
        let request = || {
            let request = Request::get("/api/sound").header(HOST, "127.0.0.1:8787");
            request.body(Body::empty()).unwrap()
        };
        let response = send(Some(Arc::new(FakeSound::default())), LOCAL, request()).await;
        assert_eq!(response.headers()["content-type"], "application/json");
        let view: serde_json::Value = serde_json::from_str(&body_of(response).await).unwrap();
        assert_eq!(
            view,
            serde_json::json!({
                "failure": null,
                "silent": true,
                "storeProblem": null,
                "programs": [{
                    "id": "mpv",
                    "name": "<img src=x onerror=alert(1)>",
                    "captured": false,
                    "on": false,
                    "reason": "turnedOff",
                    "canSwitch": true,
                    "inCall": null,
                    "notes": []
                }]
            })
        );
        assert_eq!(body_of(send(None, LOCAL, request()).await).await, "null");
    }

    #[tokio::test]
    async fn test_panel_answers_only_its_local_host() {
        for path in ["/", "/api/status"] {
            let response = get_with_host(Some("127.0.0.1:8787"), path).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert!(
                !response
                    .headers()
                    .contains_key("access-control-allow-origin"),
                "no CORS"
            );
        }
    }

    #[tokio::test]
    async fn test_localhost_only_leads_to_the_panels_address() {
        for host in ["localhost:8787", "LOCALHOST:8787"] {
            let response = get_with_host(Some(host), "/").await;
            assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
            assert_eq!(response.headers()["location"], OUR_ORIGIN);
            assert_eq!(body_of(response).await, "");
            for path in ["/api/status", "/api/sound"] {
                let response = get_with_host(Some(host), path).await;
                assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
            }
        }
    }

    #[tokio::test]
    async fn test_on_another_port_only_that_ones_host_and_origin_count() {
        let answer = async |host: &str, origin: Option<&str>, path: &str| {
            let mut request = Request::get(path).header(HOST, host);
            if let Some(origin) = origin {
                request = request.header(ORIGIN, origin);
            }
            let mut request = request.body(Body::empty()).unwrap();
            let peer = Peer(LOCAL.parse().unwrap());
            request.extensions_mut().insert(ConnectInfo(peer));
            let router = panel_router(controls(None), Address::new(8790));
            router.oneshot(request).await.unwrap()
        };
        let us = "127.0.0.1:8790";
        for (host, origin, status) in [
            (us, None, 200),
            (us, Some("http://127.0.0.1:8790"), 200),
            // Whoever has the usual port is another program
            (us, Some(OUR_ORIGIN), 403),
            ("127.0.0.1:8787", None, 403),
            ("localhost:8787", None, 403),
        ] {
            let response = answer(host, origin, "/").await;
            assert_eq!(response.status().as_u16(), status, "{host} {origin:?}");
        }
        let response = answer("localhost:8790", None, "/").await;
        assert_eq!(response.headers()["location"], "http://127.0.0.1:8790");
    }

    #[tokio::test]
    async fn test_a_taken_port_leads_to_the_next_and_then_to_any() {
        // Ports nobody has, from one the system gave
        let first = {
            let any = listen_from(0).await.unwrap();
            any.local_addr().unwrap().port()
        };
        if first > u16::MAX - 2 * PORTS {
            return;
        }
        let mut taken = Vec::new();
        for _ in 0..=PORTS {
            taken.push(listen_from(first).await.unwrap());
        }
        let ports: Vec<u16> = taken
            .iter()
            .map(|listener| listener.local_addr().unwrap().port())
            .collect();
        let near = |port: &u16| (first..first + PORTS).contains(port);
        assert!(ports[..5].is_sorted() && near(&ports[0]), "{ports:?}");
        assert!(!near(ports.last().unwrap()), "{ports:?}");
        for listener in taken {
            assert!(listener.local_addr().unwrap().ip().is_loopback());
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

    fn status_json(panel: &SharedPanel) -> serde_json::Value {
        serde_json::to_value(panel.lock().unwrap().status()).expect("status should serialize")
    }

    #[test]
    fn test_the_status_of_a_transmission_from_the_terminal() {
        let panel = creating();
        assert_eq!(
            status_json(&panel),
            serde_json::json!({ "state": "starting", "step": "image", "turn": 0, "desk": null })
        );
        let panel = live_panel();
        {
            let mut panel = panel.lock().unwrap();
            panel.viewers = 2;
            panel.set_away(true);
            panel.link_changes = 1;
        }
        assert_eq!(
            status_json(&panel),
            serde_json::json!({
                "state": "live",
                "viewerLink": "https://203.0.113.7/room/room-abc",
                "viewers": 2,
                "seconds": 0,
                "awaySeconds": 0,
                "linkChanges": 1,
                "linkIsNew": true,
                "switching": "no",
                "turn": 0,
                "desk": null
            })
        );
        panel.lock().unwrap().set_away(false);
        assert!(status_json(&panel)["awaySeconds"].is_null());
    }

    #[test]
    fn test_the_status_at_the_desk() {
        let panel = at_desk(true, false);
        let desk = serde_json::json!({ "mode": "balanced", "sound": true, "test": false });
        assert_eq!(
            status_json(&panel),
            serde_json::json!({ "state": "idle", "roomLeft": false, "turn": 0, "desk": desk })
        );
        panel.lock().unwrap().phase = Phase::Ended {
            kind: Kind::ServerFull,
            detail: "boom".to_string(),
        };
        assert_eq!(
            status_json(&panel),
            serde_json::json!({
                "state": "ended", "kind": "serverFull", "detail": "boom", "turn": 0, "desk": desk
            })
        );
        assert!(status_json(&at_desk(false, true))["desk"]["sound"].is_null());
    }

    /// The router of a panel, and what it is sent as our page does it.
    async fn post_to(controls: &Controls, path: &str, body: &str) -> u16 {
        let mut request = change("127.0.0.1:8787", Some(OUR_ORIGIN), Some(TOKEN), body);
        *request.uri_mut() = path.parse().unwrap();
        let peer = Peer(LOCAL.parse().unwrap());
        request.extensions_mut().insert(ConnectInfo(peer));
        let router = panel_router(controls.clone(), Address::new(PORT));
        router.oneshot(request).await.unwrap().status().as_u16()
    }

    #[tokio::test]
    async fn test_the_link_is_new_until_that_one_is_copied() {
        let controls = controls(None);
        let is_new = || status_json(&controls.panel)["linkIsNew"] == true;
        assert!(!is_new());
        controls.panel.lock().unwrap().link_changes = 2;
        // A page that still showed the one before
        assert_eq!(
            post_to(&controls, "/api/copied", r#"{"changes":1}"#).await,
            204
        );
        assert!(is_new());
        for _ in 0..2 {
            assert_eq!(
                post_to(&controls, "/api/copied", r#"{"changes":2}"#).await,
                204
            );
            assert!(!is_new());
        }
        // Nor does one say it of links to come
        assert_eq!(
            post_to(&controls, "/api/copied", r#"{"changes":9}"#).await,
            204
        );
        controls.panel.lock().unwrap().link_changes = 3;
        assert!(is_new());
    }

    const START: &str = r#"{"turn":0,"act":{"start":{"mode":"game","sound":true}}}"#;

    /// Everything that commands has the guards of the sound's changes.
    #[tokio::test]
    async fn test_no_order_without_our_host_origin_token_and_address() {
        let us = "127.0.0.1:8787";
        let origin = Some(OUR_ORIGIN);
        let token = Some(TOKEN);
        let evil = Some("http://evil.example");
        for (path, body) in [("/api/order", START), ("/api/copied", r#"{"changes":0}"#)] {
            for (host, origin, token, peer) in [
                ("evil.example:8787", origin, token, LOCAL),
                ("localhost:8787", origin, token, LOCAL),
                (us, None, token, LOCAL),
                (us, evil, token, LOCAL),
                (us, origin, None, LOCAL),
                (us, origin, Some("the toke"), LOCAL),
                (us, origin, token, "192.0.2.1:50000"),
            ] {
                let mut request = change(host, origin, token, body);
                *request.uri_mut() = path.parse().unwrap();
                let response = send(None, peer, request).await;
                assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path} {host}");
            }
            // And none is a link to click
            let response = get_with_host(Some(us), path).await;
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        }
    }

    #[tokio::test]
    async fn test_from_the_terminal_the_panel_does_not_command() {
        assert_eq!(post_to(&controls(None), "/api/order", START).await, 404);
    }

    #[test]
    fn test_what_an_order_says() {
        let act = |act: &str| {
            let body = format!(r#"{{"turn":7,"act":{act}}}"#);
            let order = serde_json::from_str::<OrderRequest>(&body).ok()?;
            assert_eq!(order.turn, 7);
            order.act.act()
        };
        let choice = Choice {
            mode: Mode::Game,
            sound: false,
        };
        let start = act(r#"{"start":{"mode":"game","sound":false}}"#);
        assert_eq!(start, Some(Act::Start(choice)));
        assert_eq!(act(r#""stop""#), Some(Act::Stop));
        assert_eq!(act(r#""screen""#), Some(Act::Screen));
        assert_eq!(act(r#""home""#), Some(Act::Home));
        let quit = act(r#"{"quit":{"confirmed":true}}"#);
        assert_eq!(quit, Some(Act::Quit { confirmed: true }));
        for wrong in [
            r#"{"start":{"mode":"8k","sound":false}}"#,
            r#"{"start":{"mode":"game"}}"#,
            r#"{"start":{"mode":"game","sound":false,"x":1}}"#,
            r#""quit""#,
            r#""dance""#,
        ] {
            assert_eq!(act(wrong), None, "{wrong}");
        }
    }

    /// The page's WebSocket, over a real connection: it counts from its opening to its end, and
    /// another site's does not open.
    #[tokio::test]
    async fn test_a_page_counts_for_as_long_as_it_is_open() {
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};
        let listener = listen_from(18_787).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let pages = Pages::new();
        let serving = run_panel(listener, port, live_panel(), None, None, pages.clone());
        let serving = tokio::spawn(serving);
        let open = async |origin: String| {
            let url = format!("ws://127.0.0.1:{port}/api/here");
            let mut request = url.into_client_request().unwrap();
            let headers = request.headers_mut();
            headers.insert(ORIGIN, origin.parse().unwrap());
            connect_async(request).await.map(|(socket, _)| socket)
        };
        let evil = open("http://evil.example".to_owned()).await;
        assert!(evil.is_err());
        assert!(pages.none_for().is_some());
        let ours = format!("http://127.0.0.1:{port}");
        let first = open(ours.clone()).await.unwrap();
        let second = open(ours).await.unwrap();
        let settle = async |none: bool| {
            for _ in 0..200 {
                if pages.none_for().is_some() == none {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("none: not {none}");
        };
        settle(false).await;
        // A tab that is gone without a word, as when the browser crashes
        drop(first);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(pages.none_for().is_none(), "the other is there");
        drop(second);
        settle(true).await;
        assert!(pages.none_for().unwrap() < Duration::from_secs(1));
        serving.abort();
    }
}
