//! The server goes away and comes back, with viewers that go on watching: none is lost, called again
//! without need, or there twice.

use super::*;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

/// A signaling server that does as the test says.
struct Town {
    runtime: Option<Runtime>,
    address: ServerAddr,
    state: Arc<Scene>,
}

#[derive(Default)]
struct Scene {
    /// No host is let in
    closed: AtomicBool,
    /// Rooms made; only the last is known, unless forgotten
    made: AtomicUsize,
    forgotten: AtomicBool,
    /// What the request for a room is answered, if none is made, and then the host's
    no_room: Mutex<Option<StatusCode>>,
    no_host: Mutex<Option<StatusCode>>,
    /// The host's WebSocket: what to send there. None: gone. `RoomExpired`, which is never sent, is
    /// the administrator's end
    host: Mutex<Option<UnboundedSender<ServerToHost>>>,
    /// Hosts let in, in all
    came: AtomicUsize,
    /// The viewers called, in order
    pages: Mutex<Vec<Page>>,
}

/// What a viewer got with an offer.
#[derive(Clone)]
struct Page {
    on_server: ViewerId,
    call: String,
    seen: Arc<Seen>,
    peer: Arc<dyn PeerConnection>,
}

impl Page {
    fn packets(&self) -> usize {
        self.seen.video.load(Ordering::Relaxed)
    }

    /// Whether video comes now.
    async fn watches(&self) -> bool {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let before = self.packets();
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.packets() > before
    }

    fn call(&self, live: bool) -> Option<Call> {
        let id = self.call.clone();
        Some(Call { id, live })
    }
}

impl Town {
    fn new() -> Self {
        let runtime = Runtime::new().unwrap();
        let state = Arc::new(Scene::default());
        let app = Router::new()
            .route("/rooms", post(make))
            .route("/rooms/{room}", delete(async || StatusCode::NO_CONTENT))
            .route("/ws/host/{room}", get(come))
            .with_state(Arc::clone(&state));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        runtime.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app).await
        });
        Self {
            runtime: Some(runtime),
            address: ServerAddr::parse(&address).unwrap(),
            state,
        }
    }

    fn say(&self, message: ServerToHost) {
        let host = self.state.host.lock().unwrap();
        host.as_ref().expect("a host").send(message).unwrap();
    }

    fn joins(&self, id: u32, call: Option<Call>) {
        let viewer_id = ViewerId(id);
        self.say(ServerToHost::ViewerJoined { viewer_id, call });
    }

    fn leaves(&self, id: u32, lost: bool) {
        let viewer_id = ViewerId(id);
        self.say(ServerToHost::ViewerLeft { viewer_id, lost });
    }

    fn list(&self, viewers: &[u32], calls: Option<Vec<(ViewerId, Call)>>) {
        let viewers = viewers.iter().copied().map(ViewerId).collect();
        self.say(ServerToHost::ViewerList { viewers, calls });
    }

    /// The server is gone, until [`Self::opens`].
    fn closes(&self) {
        self.state.closed.store(true, Ordering::Relaxed);
        *self.state.host.lock().unwrap() = None;
    }

    async fn opens(&self) {
        let came = self.state.came.load(Ordering::Relaxed);
        self.state.closed.store(false, Ordering::Relaxed);
        self.host(came + 1).await;
    }

    /// The host came `times` times.
    async fn host(&self, times: usize) {
        let came = || self.state.came.load(Ordering::Relaxed) >= times;
        wait_until("the host", Duration::from_secs(10), came).await;
    }

    /// The viewer of offer `number`, once it gets video.
    async fn page(&self, number: usize) -> Page {
        let page = || self.state.pages.lock().unwrap().get(number).cloned();
        let gets = || page().is_some_and(|page| page.packets() > 0);
        wait_until("a viewer that watches", Duration::from_secs(10), gets).await;
        page().unwrap()
    }

    fn offers(&self) -> usize {
        self.state.pages.lock().unwrap().len()
    }
}

impl Drop for Town {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

async fn make(
    State(state): State<Arc<Scene>>,
) -> Result<Json<common::CreateRoomResponse>, StatusCode> {
    if let Some(refused) = *state.no_room.lock().unwrap() {
        return Err(refused);
    }
    state.forgotten.store(false, Ordering::Relaxed);
    let number = state.made.fetch_add(1, Ordering::Relaxed) + 1;
    Ok(Json(common::CreateRoomResponse {
        room_id: number.to_string(),
        host_token: "token".to_owned(),
    }))
}

async fn come(
    State(state): State<Arc<Scene>>,
    Path(room): Path<usize>,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    if state.closed.load(Ordering::Relaxed) {
        return Err(StatusCode::BAD_GATEWAY);
    }
    if let Some(refused) = *state.no_host.lock().unwrap() {
        return Err(refused);
    }
    if state.forgotten.load(Ordering::Relaxed) || room != state.made.load(Ordering::Relaxed) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(ws.on_upgrade(async move |mut socket| {
        let (orders, mut to_do) = unbounded_channel();
        *state.host.lock().unwrap() = Some(orders);
        state.came.fetch_add(1, Ordering::Relaxed);
        let say = async |socket: &mut WebSocket, message: ServerToHost| {
            let text = serde_json::to_string(&message).unwrap();
            let _ = socket.send(Frame::Text(text.into())).await;
        };
        loop {
            let text = tokio::select! {
                order = to_do.recv() => match order {
                    Some(ServerToHost::RoomExpired) => {
                        let (code, reason) = common::CLOSE_ENDED;
                        let reason = reason.into();
                        let frame = axum::extract::ws::CloseFrame { code, reason };
                        let _ = socket.send(Frame::Close(Some(frame))).await;
                        return;
                    }
                    Some(message) => {
                        say(&mut socket, message).await;
                        continue;
                    }
                    None => return,
                },
                heard = socket.recv() => match heard {
                    Some(Ok(Frame::Text(text))) => text,
                    Some(Ok(_)) => continue,
                    _ => return,
                },
            };
            let HostToServer::SignalToViewer { to, message } = serde_json::from_str(&text).unwrap();
            let SignalMessage::Offer { sdp } = message else {
                continue;
            };
            let call = sdp.lines().find_map(|l| l.strip_prefix("a=ice-ufrag:"));
            let call = call.unwrap().to_owned();
            let seen = Arc::new(Seen::new(Until::Watched, Closing::Closes));
            let (peer, sdp) = answer(sdp, &seen).await;
            state.pages.lock().unwrap().push(Page {
                on_server: to,
                call,
                seen,
                peer,
            });
            let message = SignalMessage::Answer { sdp };
            say(
                &mut socket,
                ServerToHost::SignalFromViewer { from: to, message },
            )
            .await;
        }
    }))
}

/// Runs `test` while the transmission serves; how it ended, if it did first.
async fn during(
    transmission: &mut Transmission,
    town: &Town,
    panel: &SharedPanel,
    test: impl Future<Output = ()>,
) -> Option<Trouble> {
    let secret = secret();
    let feeding = feed_keyframes(transmission);
    let ended = tokio::select! {
        ended = transmission.serve(&town.address, Some(&secret), panel, "the panel") => {
            Some(ended.map(|never| match never {}).unwrap_err())
        }
        () = async {
            town.host(1).await;
            test.await;
        } => None,
    };
    feeding.abort();
    ended
}

/// The panel's count, whether it says the server is away, and the times the link changed.
fn shown(panel: &SharedPanel) -> (usize, bool, u32) {
    let panel = panel.lock().unwrap();
    (panel.viewers, panel.is_away(), panel.link_changes)
}

async fn shows(panel: &SharedPanel, expected: (usize, bool, u32)) {
    let what = format!("the panel shows {expected:?}");
    let same = || shown(panel) == expected;
    wait_until(&what, Duration::from_secs(8), same).await;
}

fn link(panel: &SharedPanel) -> String {
    match &panel.lock().unwrap().phase {
        Phase::Live { viewer_link, .. } => viewer_link.clone(),
        _ => panic!("no link"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_the_same_room_is_there_again_and_nobody_is_called_twice() {
    let (town, panel) = (Town::new(), panel::creating());
    let mut transmission = with_frames(&EncoderSlot::new());
    let test = async {
        town.joins(0, None);
        town.joins(1, None);
        let (one, two) = (town.page(0).await, town.page(1).await);
        shows(&panel, (2, false, 0)).await;
        let before = link(&panel);
        for round in 0..3 {
            town.closes();
            shows(&panel, (2, true, 0)).await;
            assert!(one.watches().await && two.watches().await, "{round}");
            town.opens().await;
            // Both WebSockets lasted
            town.list(&[0, 1], Some(vec![]));
            shows(&panel, (2, false, 0)).await;
            assert!(one.watches().await && two.watches().await, "{round}");
        }
        assert_eq!((town.offers(), link(&panel)), (2, before));
        // The server's word counts again
        town.leaves(0, false);
        shows(&panel, (1, false, 0)).await;
        assert!(!one.watches().await && two.watches().await);
    };
    assert_eq!(during(&mut transmission, &town, &panel, test).await, None);
    assert_eq!(transmission.stop().await, Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_viewer_that_comes_back_is_there_once() {
    let (town, panel) = (Town::new(), panel::creating());
    let mut transmission = with_frames(&EncoderSlot::new());
    let test = async {
        town.joins(0, None);
        let first = town.page(0).await;
        // Only its WebSocket was lost. The new one comes before the old one is missed
        town.joins(1, first.call(true));
        town.leaves(0, true);
        shows(&panel, (1, false, 0)).await;
        assert!(first.watches().await);
        // Or after
        town.leaves(1, true);
        assert!(first.watches().await);
        town.joins(2, first.call(true));
        assert!(first.watches().await);
        // Or while the host was away, and it hears of it in the list
        town.closes();
        shows(&panel, (1, true, 0)).await;
        town.opens().await;
        town.list(&[3], Some(vec![(ViewerId(3), first.call(true).unwrap())]));
        assert!(first.watches().await);
        assert_eq!((town.offers(), shown(&panel)), (1, (1, false, 0)));

        // Its video was lost too: another, and the old one ends though nobody said it left
        town.joins(4, first.call(false));
        let second = town.page(1).await;
        shows(&panel, (1, false, 0)).await;
        assert_eq!(second.on_server, ViewerId(4));
        assert!(second.watches().await && !first.watches().await);
        town.leaves(3, true);
        // It says the video comes, and it is not so
        town.joins(5, first.call(true));
        let third = town.page(2).await;
        shows(&panel, (2, false, 0)).await;
        assert!(third.watches().await && second.watches().await);
        town.leaves(5, false);
        town.leaves(4, false);
        shows(&panel, (0, false, 0)).await;
        assert!(!third.watches().await && !second.watches().await);
    };
    assert_eq!(during(&mut transmission, &town, &panel, test).await, None);
    assert_eq!(transmission.stop().await, Vec::<String>::new());
}

/// The new room counts its viewers from 0: they are not the old ones.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_room_that_is_gone_gives_a_new_link_and_keeps_who_watches() {
    let (town, panel) = (Town::new(), panel::creating());
    let mut transmission = with_frames(&EncoderSlot::new());
    let test = async {
        town.joins(0, None);
        let old = town.page(0).await;
        let before = link(&panel);
        town.closes();
        town.state.forgotten.store(true, Ordering::Relaxed);
        town.opens().await;
        shows(&panel, (1, false, 1)).await;
        assert_ne!(link(&panel), before);
        town.list(&[], Some(vec![]));
        assert!(old.watches().await);
        town.joins(0, None);
        let new = town.page(1).await;
        shows(&panel, (2, false, 1)).await;
        assert!(old.watches().await && new.watches().await);
        town.leaves(0, false);
        shows(&panel, (1, false, 1)).await;
        assert!(old.watches().await && !new.watches().await);
    };
    assert_eq!(during(&mut transmission, &town, &panel, test).await, None);
    assert_eq!(transmission.stop().await, Vec::<String>::new());
    assert_eq!(town.state.made.load(Ordering::Relaxed), 2);
}

/// Its pages let go of the video when the host goes, and wait to be called.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_old_server_has_everyone_called_again() {
    let (town, panel) = (Town::new(), panel::creating());
    let mut transmission = with_frames(&EncoderSlot::new());
    let test = async {
        town.joins(0, None);
        let first = town.page(0).await;
        town.closes();
        shows(&panel, (1, true, 0)).await;
        town.opens().await;
        town.list(&[0], None);
        let second = town.page(1).await;
        shows(&panel, (1, false, 0)).await;
        assert!(second.watches().await && !first.watches().await);
    };
    assert_eq!(during(&mut transmission, &town, &panel, test).await, None);
}

/// Neither an end nor an error: the network just carries nothing.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_server_that_says_nothing_is_lost() {
    let (town, panel) = (Town::new(), panel::creating());
    let mut transmission = with_frames(&EncoderSlot::new());
    // Less than between two pings
    transmission.patience.silence = Duration::from_secs(3);
    let test = async {
        town.host(2).await;
        assert_eq!(town.state.made.load(Ordering::Relaxed), 1, "the same room");
    };
    assert_eq!(during(&mut transmission, &town, &panel, test).await, None);
    // While it answers the pings, it is there
    let town = Town::new();
    transmission.patience.silence = PING_EVERY + Duration::from_secs(2);
    let test = tokio::time::sleep(Duration::from_secs(9));
    assert_eq!(during(&mut transmission, &town, &panel, test).await, None);
    assert_eq!(town.state.came.load(Ordering::Relaxed), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_without_a_server_it_ends_only_if_nobody_watches() {
    let (town, panel) = (Town::new(), panel::creating());
    let mut transmission = with_frames(&EncoderSlot::new());
    transmission.patience.useless = Duration::from_secs(2);
    let left = Mutex::new(None);
    let test = async {
        // Nobody, but a server
        tokio::time::sleep(Duration::from_secs(3)).await;
        town.joins(0, None);
        let page = town.page(0).await;
        town.closes();
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(page.watches().await);
        // The page is closed: noticed by its silence
        let _ = page.peer.close().await;
        *left.lock().unwrap() = Some(Instant::now());
        std::future::pending().await
    };
    let ended = during(&mut transmission, &town, &panel, test).await;
    let took = left.lock().unwrap().unwrap().elapsed();
    assert_eq!(
        ended.as_ref().map(|why| why.detail.as_str()),
        Some(
            "no connection to the server for 2 s, and nobody watching: the capture stopped. Start \
             again when the server is back"
        )
    );
    assert!((6.5..10.5).contains(&took.as_secs_f64()), "{took:?}");
    assert_eq!(shown(&panel).0, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_stop_without_a_server_is_as_quick() {
    let slot = EncoderSlot::new();
    let (town, panel) = (Town::new(), panel::creating());
    let mut transmission = with_frames(&slot);
    transmission.held.encoder = Some(fake_encoder(&slot, false).await.unwrap().0);
    let test = async {
        town.joins(0, None);
        town.page(0).await;
        town.closes();
        shows(&panel, (1, true, 0)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    assert_eq!(during(&mut transmission, &town, &panel, test).await, None);
    let start = Instant::now();
    let (_, freed) = tokio::join!(transmission.stop(), async {
        slot.free().await;
        start.elapsed()
    });
    assert!(freed < Duration::from_millis(300), "{freed:?}");
    assert!(start.elapsed() < ROOM_LIMIT_AWAY + Duration::from_millis(500));
}

/// The rate is about the viewers' links, and those are as they were.
#[tokio::test(flavor = "multi_thread")]
async fn test_the_rate_does_not_notice_the_server() {
    let (town, panel) = (Town::new(), panel::creating());
    let mut transmission = with_frames(&EncoderSlot::new());
    let set = Arc::new(Mutex::new(Vec::new()));
    let sets = Arc::clone(&set);
    let setter = crate::video::RateSetter {
        ceiling_bps: 6_000_000,
        set: Arc::new(move |bps| sets.lock().unwrap().push(bps)),
    };
    let source = transmission.source.take().unwrap();
    let source = source
        .with_pacing(Some(6_000_000), 30, 1.3)
        .with_rate_setter(setter);
    transmission.source = Some(source.clone());
    // As much as the rate asks for, as an encoder: it can climb then
    let stream = {
        let set = Arc::clone(&set);
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_millis(33));
            loop {
                ticks.tick().await;
                let bps = set.lock().unwrap().last().copied().unwrap_or(1_000_000);
                source.send_sized_for_test(0x41, bps as usize / 8 / 30, Duration::ZERO);
            }
        })
    };
    let before = Mutex::new(0);
    let test = async {
        town.joins(0, None);
        let page = town.page(0).await;
        // The first reports are in, and it began to climb
        tokio::time::sleep(Duration::from_secs(4)).await;
        *before.lock().unwrap() = *set.lock().unwrap().last().unwrap();
        for viewer in 1..4 {
            town.closes();
            tokio::time::sleep(Duration::from_secs(2)).await;
            town.opens().await;
            town.list(&[], Some(vec![]));
            town.joins(viewer, page.call(true));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert!(page.watches().await);
        assert_eq!(town.offers(), 1);
    };
    assert_eq!(during(&mut transmission, &town, &panel, test).await, None);
    stream.abort();
    let (set, before) = (set.lock().unwrap(), *before.lock().unwrap());
    println!("rates set: {set:?}");
    assert!(set.is_sorted(), "it went down: {set:?}");
    assert!(*set.last().unwrap() > before, "nor did it stop climbing");
}

/// The administrator closes the room: it stops, whoever watches, and makes no other.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_room_that_the_administrator_closed_is_the_end() {
    let (town, panel) = (Town::new(), panel::creating());
    let mut transmission = with_frames(&EncoderSlot::new());
    let test = async {
        town.joins(0, None);
        town.page(0).await;
        town.say(ServerToHost::RoomExpired);
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    let ended = during(&mut transmission, &town, &panel, test).await;
    assert_eq!(ended.expect("it ended").kind, Kind::RoomEnded);
    assert_eq!(town.state.made.load(Ordering::Relaxed), 1);
    assert_eq!(transmission.stop().await, Vec::<String>::new());

    // Or while it was away, and it hears of it when it comes back
    for (status, kind) in [
        (StatusCode::GONE, Kind::RoomEnded),
        (StatusCode::FORBIDDEN, Kind::Blocked),
    ] {
        let (town, panel) = (Town::new(), panel::creating());
        let mut transmission = with_frames(&EncoderSlot::new());
        let test = async {
            town.joins(0, None);
            town.page(0).await;
            *town.state.no_host.lock().unwrap() = Some(status);
            *town.state.host.lock().unwrap() = None;
            tokio::time::sleep(Duration::from_secs(5)).await;
        };
        let ended = during(&mut transmission, &town, &panel, test).await;
        assert_eq!(ended.expect("it ended").kind, kind);
        assert_eq!(town.state.made.load(Ordering::Relaxed), 1);
        assert_eq!(transmission.stop().await, Vec::<String>::new());
    }
}

/// The server started again and wants what this program does not have: who watches goes on, and
/// when nobody does it ends at once, with the reason.
#[tokio::test(flavor = "multi_thread")]
async fn test_no_other_room_for_this_program() {
    let (town, panel) = (Town::new(), panel::creating());
    let mut transmission = with_frames(&EncoderSlot::new());
    let test = async {
        town.joins(0, None);
        let page = town.page(0).await;
        *town.state.no_room.lock().unwrap() = Some(StatusCode::UPGRADE_REQUIRED);
        town.state.forgotten.store(true, Ordering::Relaxed);
        *town.state.host.lock().unwrap() = None;
        shows(&panel, (1, true, 0)).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(page.watches().await);
        page.peer.close().await.unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
    };
    let ended = during(&mut transmission, &town, &panel, test).await;
    assert_eq!(ended.expect("it ended").kind, Kind::OldVersion);
    assert_eq!(transmission.stop().await, Vec::<String>::new());

    // A full one may have a place later
    let (town, panel) = (Town::new(), panel::creating());
    let mut transmission = with_frames(&EncoderSlot::new());
    let test = async {
        *town.state.no_room.lock().unwrap() = Some(StatusCode::TOO_MANY_REQUESTS);
        town.state.forgotten.store(true, Ordering::Relaxed);
        *town.state.host.lock().unwrap() = None;
        shows(&panel, (0, true, 0)).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        *town.state.no_room.lock().unwrap() = None;
        shows(&panel, (0, false, 1)).await;
    };
    let ended = during(&mut transmission, &town, &panel, test).await;
    assert_eq!(ended, None);
    assert_eq!(transmission.stop().await, Vec::<String>::new());
}
