//! Transmissions against a signaling server and a viewer made up here, on loopback, with the test
//! file or a thread in the encoder's place: no GPU, no portal, no PipeWire.

mod away;
mod desk;

use super::*;
use crate::{encoder_slot::tests::fake_encoder, panel, parse_args};
use axum::{
    Json, Router,
    extract::{
        Path, State,
        ws::{Message as Frame, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::{delete, get, post},
};
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use std::{
    collections::HashSet,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};
use tokio::runtime::Runtime;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCIceGatheringState, RTCSessionDescription,
};

/// Rooms the real server has at most.
const MAX_ROOMS: usize = 10;

/// How far the server goes before it stops answering.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Until {
    /// The request for a room gets no answer
    Asked,
    /// Nor does the WebSocket
    Room,
    /// Nobody comes
    Live,
    /// A viewer comes and does not answer the offer
    Offered,
    /// A viewer watches
    Watched,
}

/// A signaling server with at most one viewer, in a runtime of its own: the tasks of the test's
/// are then the transmission's alone.
struct Server {
    runtime: Option<Runtime>,
    address: ServerAddr,
    seen: Arc<Seen>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Closing {
    Closes,
    Old,
    Hangs,
}

struct Seen {
    until: Until,
    /// How it answers the request to close a room: as asked, as a server from before that request
    /// (404), or never
    closing: Closing,
    /// Rooms made and not closed, by their number
    rooms: Mutex<HashSet<usize>>,
    made: AtomicUsize,
    /// Hosts that left with their room there: its viewers hear that the host is away
    left_first: AtomicUsize,
    /// Host connections open now
    hosts: AtomicUsize,
    /// Offers that reached the viewer
    offers: AtomicUsize,
    video: AtomicUsize,
    audio: AtomicUsize,
}

impl Seen {
    fn new(until: Until, closing: Closing) -> Self {
        Self {
            until,
            closing,
            rooms: Mutex::default(),
            made: AtomicUsize::new(0),
            left_first: AtomicUsize::new(0),
            hosts: AtomicUsize::new(0),
            offers: AtomicUsize::new(0),
            video: AtomicUsize::new(0),
            audio: AtomicUsize::new(0),
        }
    }
}

impl Server {
    fn new(until: Until) -> Self {
        Self::closing(until, Closing::Closes)
    }

    fn closing(until: Until, closing: Closing) -> Self {
        let runtime = Runtime::new().unwrap();
        let seen = Arc::new(Seen::new(until, closing));
        let app = Router::new()
            .route("/rooms", post(room))
            .route("/rooms/{room}", delete(close))
            .route("/ws/host/{room}", get(host))
            .with_state(Arc::clone(&seen));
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
            seen,
        }
    }

    fn rooms(&self) -> usize {
        self.seen.rooms.lock().unwrap().len()
    }

    fn reached(&self) -> bool {
        let is = |count: &AtomicUsize| count.load(Ordering::Relaxed) > 0;
        match self.seen.until {
            // Nothing to see from here: some time for the request to leave
            Until::Asked | Until::Room => true,
            Until::Live => is(&self.seen.hosts),
            Until::Offered => is(&self.seen.offers),
            Until::Watched => is(&self.seen.video),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

async fn room(
    State(seen): State<Arc<Seen>>,
) -> Result<Json<common::CreateRoomResponse>, StatusCode> {
    if seen.until == Until::Asked {
        std::future::pending::<()>().await;
    }
    let number = seen.made.fetch_add(1, Ordering::Relaxed);
    let mut rooms = seen.rooms.lock().unwrap();
    if rooms.len() >= MAX_ROOMS {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    rooms.insert(number);
    Ok(Json(common::CreateRoomResponse {
        room_id: number.to_string(),
        host_token: format!("token-{number}"),
    }))
}

async fn close(
    State(seen): State<Arc<Seen>>,
    Path(room): Path<usize>,
    headers: HeaderMap,
) -> StatusCode {
    match seen.closing {
        Closing::Closes => {}
        Closing::Old => return StatusCode::NOT_FOUND,
        Closing::Hangs => std::future::pending().await,
    }
    assert_eq!(headers["authorization"], format!("Bearer token-{room}"));
    assert!(seen.rooms.lock().unwrap().remove(&room), "closed once");
    StatusCode::NO_CONTENT
}

async fn host(
    State(seen): State<Arc<Seen>>,
    Path(room): Path<usize>,
    ws: WebSocketUpgrade,
) -> Response {
    if seen.until == Until::Room {
        std::future::pending::<()>().await;
    }
    ws.on_upgrade(move |socket| async move {
        seen.hosts.fetch_add(1, Ordering::Relaxed);
        viewer(socket, &seen).await;
        if seen.rooms.lock().unwrap().contains(&room) {
            seen.left_first.fetch_add(1, Ordering::Relaxed);
        }
        seen.hosts.fetch_sub(1, Ordering::Relaxed);
    })
}

/// The viewer, until the host leaves.
async fn viewer(mut socket: WebSocket, seen: &Arc<Seen>) {
    let say = async |socket: &mut WebSocket, message: &ServerToHost| {
        let text = serde_json::to_string(message).unwrap();
        let _ = socket.send(Frame::Text(text.into())).await;
    };
    let viewer_id = ViewerId(0);
    if seen.until != Until::Live {
        say(
            &mut socket,
            &ServerToHost::ViewerJoined {
                viewer_id,
                call: None,
            },
        )
        .await;
    }
    let mut peer = None;
    while let Some(Ok(message)) = socket.recv().await {
        let Frame::Text(text) = message else { continue };
        let Ok(HostToServer::SignalToViewer { message, .. }) = serde_json::from_str(&text) else {
            panic!("not for a viewer");
        };
        let SignalMessage::Offer { sdp } = message else {
            continue;
        };
        seen.offers.fetch_add(1, Ordering::Relaxed);
        if seen.until == Until::Watched {
            let (answered, answer) = answer(sdp, seen).await;
            peer = Some(answered);
            let message = SignalMessage::Answer { sdp: answer };
            let from = viewer_id;
            say(
                &mut socket,
                &ServerToHost::SignalFromViewer { from, message },
            )
            .await;
        }
    }
    if let Some(peer) = peer {
        let _ = peer.close().await;
    }
}

struct Browser {
    gathered: tokio::sync::mpsc::Sender<()>,
    seen: Arc<Seen>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Browser {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    async fn on_track(&self, track: Arc<dyn webrtc::media_stream::track_remote::TrackRemote>) {
        use webrtc::media_stream::track_remote::TrackRemoteEvent;
        let seen = Arc::clone(&self.seen);
        tokio::spawn(async move {
            let video = track.kind().await == rtc::rtp_transceiver::rtp_sender::RtpCodecKind::Video;
            while let Some(event) = track.poll().await {
                match event {
                    TrackRemoteEvent::OnRtpPacket(_) => {
                        let count = if video { &seen.video } else { &seen.audio };
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                    TrackRemoteEvent::OnEnded => break,
                    _ => {}
                }
            }
        });
    }
}

/// A viewer on loopback for the offer, and its answer.
async fn answer(offer: String, seen: &Arc<Seen>) -> (Arc<dyn PeerConnection>, String) {
    let mut media = MediaEngine::default();
    media.register_default_codecs().unwrap();
    // With receiver reports, as a browser
    let reports = register_default_interceptors(Default::default(), &mut media).unwrap();
    let (gathered, mut complete) = tokio::sync::mpsc::channel(1);
    let peer = PeerConnectionBuilder::new()
        .with_media_engine(media)
        .with_interceptor_registry(reports)
        .with_handler(Arc::new(Browser {
            gathered,
            seen: Arc::clone(seen),
        }))
        .with_udp_addrs(vec!["127.0.0.1:0"])
        .build()
        .await
        .unwrap();
    let offer = RTCSessionDescription::offer(offer).unwrap();
    peer.set_remote_description(offer).await.unwrap();
    let answer = peer.create_answer(None).await.unwrap();
    peer.set_local_description(answer).await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), complete.recv()).await;
    let answer = peer.local_description().await.unwrap().sdp;
    (Arc::new(peer), answer)
}

fn options(arguments: &[&str]) -> Options {
    let all = ["streamer-client", "127.0.0.1:1"].into_iter();
    parse_args(all.chain(arguments.iter().copied()).map(str::to_owned)).unwrap()
}

fn secret() -> Secret {
    Secret::new("a-secret-of-this-test-and-nothing-else".to_owned()).unwrap()
}

fn transmission(slot: &EncoderSlot) -> Transmission {
    Transmission {
        // Nothing leaves this PC
        stun: None,
        ..Transmission::new(slot.clone())
    }
}

/// One whose frames come from the test, not from a file.
fn with_frames(slot: &EncoderSlot) -> Transmission {
    let (frames, _) = broadcast::channel(FRAME_CHANNEL_CAPACITY);
    Transmission {
        source: Some(FrameSource::new(frames, None, TEST_VIDEO_H264_LEVEL)),
        ..transmission(slot)
    }
}

async fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < limit, "{what}: not within {limit:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A keyframe over and over: a viewer that watches gets a picture at once.
fn feed_keyframes(transmission: &Transmission) -> JoinHandle<()> {
    let source = transmission.source.clone().unwrap();
    tokio::spawn(async move {
        let start = Instant::now();
        loop {
            for nal in [0x67, 0x68, 0x65] {
                source.send_for_test(nal, start.elapsed());
            }
            tokio::time::sleep(Duration::from_millis(33)).await;
        }
    })
}

fn tasks() -> usize {
    tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks()
}

/// Nothing of the transmission is left: no task, no encoder, and the server saw the host leave.
async fn assert_clean(what: &str, before: usize, slot: &EncoderSlot, server: &Server) {
    let limit = Duration::from_secs(3);
    wait_until(&format!("{what}: tasks"), limit, || tasks() <= before).await;
    assert!(slot.is_free(), "{what}: an encoder runs");
    let hosts = || server.seen.hosts.load(Ordering::Relaxed);
    wait_until(&format!("{what}: host"), limit, || hosts() == 0).await;
    assert_eq!(server.rooms(), 0, "{what}: a room is left");
}

/// Serves until the server says it got where it goes, plus `more`, and drops that there.
async fn serve_until(transmission: &mut Transmission, server: &Server, more: Duration) {
    let (panel, secret) = (panel::creating(), secret());
    tokio::select! {
        ended = transmission.serve(&server.address, Some(&secret), &panel, "the panel") => panic!("{ended:?}"),
        () = async {
            wait_until("the phase", Duration::from_secs(20), || server.reached()).await;
            tokio::time::sleep(more).await;
        } => {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_stop_in_any_phase_of_the_room_leaves_nothing() {
    let slot = EncoderSlot::new();
    let before = tasks();
    // Never started
    assert!(transmission(&slot).stop().await.is_empty());
    for until in [
        Until::Asked,
        Until::Room,
        Until::Live,
        Until::Offered,
        Until::Watched,
    ] {
        let server = Server::new(until);
        let mut transmission = with_frames(&slot);
        transmission.held.encoder = Some(fake_encoder(&slot, false).await.unwrap().0);
        let feeding = feed_keyframes(&transmission);
        serve_until(&mut transmission, &server, Duration::from_millis(100)).await;
        feeding.abort();
        let _ = feeding.await;
        assert!(!slot.is_free());
        let start = Instant::now();
        let problems = transmission.stop().await;
        if until == Until::Asked {
            // No answer to wait for longer: there may be a room, or not
            assert_eq!(problems, [ROOM_NOT_CLOSED]);
            assert!(start.elapsed() < ROOM_LIMIT + Duration::from_millis(500));
        } else {
            assert_eq!(problems, Vec::<String>::new(), "{until:?}");
            assert!(start.elapsed() < Duration::from_secs(1), "{until:?}");
        }
        assert_clean(&format!("{until:?}"), before, &slot, &server).await;
        let left_first = server.seen.left_first.load(Ordering::Relaxed);
        assert_eq!(left_first, 0, "{until:?}: the room goes first");
    }
}

/// At each of these moments something else is halfway: the room, the WebSocket, the offer, the
/// answer, the connection.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_stop_at_any_moment_leaves_nothing() {
    let slot = EncoderSlot::new();
    let before = tasks();
    let server = Server::new(Until::Watched);
    let (panel, secret) = (panel::creating(), secret());
    for ms in 0..60 {
        let mut transmission = with_frames(&slot);
        transmission.held.encoder = Some(fake_encoder(&slot, false).await.unwrap().0);
        tokio::select! {
            ended = transmission.serve(&server.address, Some(&secret), &panel, "the panel") => panic!("{ended:?}"),
            () = tokio::time::sleep(Duration::from_millis(ms)) => {}
        }
        assert_eq!(transmission.stop().await, Vec::<String>::new(), "{ms} ms");
        assert_clean(&format!("{ms} ms"), before, &slot, &server).await;
    }
    assert!(server.seen.offers.load(Ordering::Relaxed) > 0, "got to it");
}

/// Its rooms go on, as they did: the program is not kept, nor told of a problem.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_server_that_cannot_close_a_room_changes_nothing() {
    let slot = EncoderSlot::new();
    let server = Server::closing(Until::Live, Closing::Old);
    let mut transmission = with_frames(&slot);
    serve_until(&mut transmission, &server, Duration::ZERO).await;
    let start = Instant::now();
    assert_eq!(transmission.stop().await, Vec::<String>::new());
    assert!(start.elapsed() < Duration::from_secs(1));
    let hosts = || server.seen.hosts.load(Ordering::Relaxed);
    wait_until("the host left", Duration::from_secs(1), || hosts() == 0).await;
    assert_eq!(server.rooms(), 1);
}

/// The server does not answer the request to close the room, or is gone: the encoder ends as soon
/// as ever, and the rest within its limit.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_room_that_does_not_close_does_not_keep_the_encoder() {
    for gone in [false, true] {
        let slot = EncoderSlot::new();
        let mut server = Server::closing(Until::Live, Closing::Hangs);
        let mut transmission = with_frames(&slot);
        transmission.held.encoder = Some(fake_encoder(&slot, false).await.unwrap().0);
        serve_until(&mut transmission, &server, Duration::ZERO).await;
        if gone {
            server.runtime.take().unwrap().shutdown_background();
        }
        let start = Instant::now();
        let (problems, freed) = tokio::join!(transmission.stop(), async {
            slot.free().await;
            start.elapsed()
        });
        assert!(freed < Duration::from_millis(300), "{gone}: {freed:?}");
        assert_eq!(problems, [ROOM_NOT_CLOSED], "{gone}");
        let took = start.elapsed();
        assert!(took < PART_LIMIT + Duration::from_millis(300), "{took:?}");
    }
}

/// More than the server has places for, one after the other.
#[tokio::test(flavor = "multi_thread")]
async fn test_15_transmissions_do_not_fill_the_server() {
    let slot = EncoderSlot::new();
    let server = Server::new(Until::Watched);
    for cycle in 0..15 {
        server.seen.video.store(0, Ordering::Relaxed);
        let mut transmission = with_frames(&slot);
        let feeding = feed_keyframes(&transmission);
        serve_until(&mut transmission, &server, Duration::ZERO).await;
        feeding.abort();
        assert_eq!(transmission.stop().await, Vec::<String>::new());
        assert_eq!(server.rooms(), 0, "{cycle}");
    }
    assert_eq!(server.seen.made.load(Ordering::Relaxed), 15);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_part_that_hangs_or_breaks_does_not_keep_the_others() {
    let slot = EncoderSlot::new();
    let server = Server::new(Until::Offered);
    let mut transmission = with_frames(&slot);
    let (stuck, release) = fake_encoder(&slot, true).await.unwrap();
    transmission.held.encoder = Some(stuck);
    serve_until(&mut transmission, &server, Duration::from_millis(100)).await;
    let session = transmission.held.sessions.values().next().unwrap();
    let closing = Arc::clone(&session.closing);
    // One that never ends, one that panics
    let hangs = std::future::pending::<Option<Offered>>();
    transmission.held.changing.spawn(hangs);
    transmission.held.file = Some(tokio::spawn(async { panic!("expected in this test") }));
    let start = Instant::now();
    let mut problems = transmission.stop().await;
    problems.sort();
    assert_eq!(
        problems,
        [
            "a viewer's connection did not close in time",
            "the encoder did not stop within 5 s"
        ]
    );
    assert!(start.elapsed() < Duration::from_millis(5500));
    assert!(closing.load(Ordering::Relaxed), "the session was closed");
    let hosts = || server.seen.hosts.load(Ordering::Relaxed);
    wait_until("the host left", Duration::from_secs(1), || hosts() == 0).await;
    assert!(!slot.is_free(), "no other encoder starts");
    drop(release);
    tokio::time::timeout(Duration::from_secs(1), slot.free())
        .await
        .expect("free once it ends");
}

/// How the program's end goes, and after how long, with an encoder that ends `encoder` after it is
/// told to (never: `None`), a part that takes its whole limit, and a second signal at `again`.
async fn end_of_program(encoder: Option<u64>, again: Option<u64>) -> (Result<(), String>, f64) {
    let slot = EncoderSlot::new();
    let mut transmission = with_frames(&slot);
    let (running, release) = fake_encoder(&slot, true).await.unwrap();
    transmission.held.encoder = Some(running);
    let hangs = std::future::pending::<Option<Offered>>();
    transmission.held.changing.spawn(hangs);
    let start = Instant::now();
    let _never = match encoder {
        Some(ms) => {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(ms));
                drop(release);
            });
            None
        }
        None => Some(release),
    };
    let again = async {
        match again {
            Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
            None => std::future::pending().await,
        }
        "SIGINT again".to_owned()
    };
    let ended = stop_before_exit(transmission, again).await;
    let took = start.elapsed().as_secs_f64();
    assert_eq!(slot.is_free(), ended.is_ok(), "told if it still runs");
    (ended, took)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_second_signal_waits_for_the_encoder_alone_and_not_for_ever() {
    let (once, soon, at_once, never, late) = tokio::join!(
        end_of_program(Some(1000), None),
        end_of_program(Some(1000), Some(200)),
        // Before anything was even told to stop
        end_of_program(Some(1000), Some(0)),
        end_of_program(None, Some(200)),
        // The 5 s are over by then
        end_of_program(None, Some(5500)),
    );
    // Everything is waited for, the part that takes 3 s too
    assert_eq!(once.0, Ok(()));
    assert!((2.9..3.6).contains(&once.1), "{once:?}");
    for ended in [soon, at_once] {
        assert_eq!(ended.0, Ok(()));
        assert!((0.9..1.6).contains(&ended.1), "{ended:?}");
    }
    // From the first signal, not from the second
    assert!((4.9..5.15).contains(&never.1), "{never:?}");
    assert!((5.4..5.9).contains(&late.1), "{late:?}");
    for ended in [never, late] {
        let problem = ended.0.unwrap_err();
        assert!(problem.contains("exiting with it stuck"), "{problem}");
    }
}

/// With nothing left but what is not the encoder, the second signal ends it there.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_second_signal_without_an_encoder_exits_at_once() {
    let slot = EncoderSlot::new();
    let mut transmission = with_frames(&slot);
    let hangs = std::future::pending::<Option<Offered>>();
    transmission.held.changing.spawn(hangs);
    let start = Instant::now();
    let again = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        "SIGINT again".to_owned()
    };
    assert_eq!(stop_before_exit(transmission, again).await, Ok(()));
    assert!(start.elapsed() < Duration::from_millis(600));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_end_that_panics_is_told_and_the_rest_ends() {
    let mut parts = JoinSet::new();
    let (done, ended) = tokio::sync::oneshot::channel();
    part(&mut parts, "one", async { panic!("expected in this test") });
    part(&mut parts, "the other", async {
        let _ = done.send(());
    });
    let mut broke = 0;
    while let Some(end) = parts.join_next().await {
        broke += usize::from(end.is_err());
    }
    assert_eq!(broke, 1);
    assert!(ended.await.is_ok());
}

/// The test tone, in a build that has it.
fn sound() -> Option<StartAudio> {
    #[cfg(feature = "audio")]
    return Some(Arc::new(crate::audio::start_test_tone));
    #[cfg(not(feature = "audio"))]
    None
}

/// What this process has open.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Usage {
    threads: usize,
    tasks: usize,
    files: usize,
    memory_kb: usize,
}

impl Usage {
    fn now() -> Self {
        let count = |dir| std::fs::read_dir(dir).unwrap().count();
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let memory = status.lines().find_map(|l| l.strip_prefix("VmRSS:"));
        let memory = memory.unwrap().trim().trim_end_matches(" kB");
        Self {
            threads: count("/proc/self/task"),
            tasks: tasks(),
            files: count("/proc/self/fd"),
            memory_kb: memory.parse().unwrap(),
        }
    }

    /// Once what ends a moment later has ended: when nothing changes for half a second.
    async fn settled() -> Self {
        let mut last = Self::now();
        let mut since = Instant::now();
        while since.elapsed() < Duration::from_millis(500) {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let now = Self::now();
            if (now.threads, now.tasks, now.files) != (last.threads, last.tasks, last.files) {
                since = Instant::now();
            }
            last = now;
        }
        last
    }
}

/// Runs `test` of this file in a process of its own: what it counts is then its own alone.
fn alone(test: &str) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored", "--nocapture"])
        .arg(format!("transmission::tests::{test}"))
        .current_dir(root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines().filter(|l| l.starts_with("usage")) {
        println!("{line}");
    }
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // It was the transmission that ended
    for line in ["viewer left", "connection state: closed", "Error sending"] {
        assert!(!text.contains(line), "{line:?} in\n{text}");
    }
}

#[test]
fn test_20_transmissions_leave_nothing_behind() {
    alone("cycles_with_the_test_file");
}

/// Cycles before the first measurement: they fill what is only filled once.
const FIRST: usize = 5;

/// How many are measured: 20, or TRANSMISSION_CYCLES for a longer look at the memory.
fn cycles() -> usize {
    let given = std::env::var("TRANSMISSION_CYCLES").ok();
    given.map_or(20, |cycles| cycles.parse().expect("a number"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run by test_20_transmissions_leave_nothing_behind, alone in its process"]
async fn cycles_with_the_test_file() {
    let slot = EncoderSlot::new();
    let server = Server::new(Until::Watched);
    let options = options(&["--source", "file"]);
    let mut before = None;
    for cycle in 0..FIRST + cycles() {
        if cycle == FIRST {
            before = Some(Usage::settled().await);
        }
        server.seen.video.store(0, Ordering::Relaxed);
        server.seen.audio.store(0, Ordering::Relaxed);
        let mut transmission = transmission(&slot);
        transmission
            .start(&options, sound(), &panel::creating())
            .await
            .unwrap();
        transmission.held.encoder = Some(fake_encoder(&slot, false).await.unwrap().0);
        let feeding = feed_keyframes(&transmission);
        serve_until(&mut transmission, &server, Duration::from_millis(100)).await;
        feeding.abort();
        let _ = feeding.await;
        if cfg!(feature = "audio") {
            let packets = || server.seen.audio.load(Ordering::Relaxed);
            wait_until("the sound", Duration::from_secs(5), || packets() > 0).await;
        }
        assert_eq!(transmission.stop().await, Vec::<String>::new(), "{cycle}");
        if cycle % 10 == 0 {
            println!("usage {cycle}: {} kB", Usage::now().memory_kb);
        }
    }
    let (before, after) = (before.unwrap(), Usage::settled().await);
    println!("usage before {before:?}");
    println!("usage after  {after:?}");
    assert_eq!(
        (after.threads, after.tasks, after.files),
        (before.threads, before.tasks, before.files)
    );
    let grown = after.memory_kb.saturating_sub(before.memory_kb);
    assert!(grown < 8 * 1024, "{grown} kB more");
}
