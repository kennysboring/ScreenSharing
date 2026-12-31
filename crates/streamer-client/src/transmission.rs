//! A transmission, from its source to its end: the frames, the sound, the room and the viewers'
//! sessions. The program can run several, one after the other ([`EncoderSlot`]).
//!
//! What has to be given back is in [`Held`] from the moment there is something to give back, not
//! in the futures of [`Transmission::start`] and [`Transmission::serve`]: those can be dropped
//! wherever they are, and [`Transmission::stop`] still finds everything.

use crate::{
    ADAPTATION_INTERVAL, Adaptation, FRAME_CHANNEL_CAPACITY, Options, SourceKind, StartAudio,
    audio::{AudioSource, SoundThreads},
    encoder_slot::{EncoderSlot, EncoderThread, STOP_LIMIT},
    handshake,
    panel::{Phase, SharedPanel, Step, Switching},
    peer::{STUN_URL, Session, SessionEvents, make_offer},
    pressure::QueuePressure,
    signaling::{Access, Line, NoLine, OpenRoom, ServerAddr},
    trouble::{Kind, Trouble},
    video::{EncodedFrame, FrameSource, TEST_VIDEO_H264_LEVEL, TEST_VIDEO_PATH, start_test_source},
};
use common::{Call, HostToServer, ServerToHost, SignalMessage, ViewerId, secret::Secret};
use futures_util::{
    SinkExt, StreamExt,
    future::BoxFuture,
    stream::{SplitSink, SplitStream},
};
use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    future::Future,
    sync::Arc,
    time::Duration,
};
use streamer_client::proactive_idr;
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time::Instant,
};
use tokio_tungstenite::tungstenite::Message;

mod switching;
use switching::{AskScreen, Swap};
#[cfg_attr(not(any(feature = "screen", test)), allow(unused_imports))]
pub use switching::{Chosen, Dialog, Opened, Outlet, picture};
use webrtc::peer_connection::RTCIceCandidateInit;

/// How long each part but the encoder may take to end (see `encoder_slot::STOP_LIMIT`).
pub const PART_LIMIT: Duration = Duration::from_secs(3);
/// How long the server may take to close the room, within that.
const ROOM_LIMIT: Duration = Duration::from_secs(2);
/// The same with the server away: it may have come back this moment.
const ROOM_LIMIT_AWAY: Duration = Duration::from_secs(1);

/// How long each step of getting back to the server may take.
const STEP_LIMIT: Duration = Duration::from_secs(10);
/// The waits between two attempts: 1, 2, 4 and 8 s, and then this.
const LONGEST_WAIT: Duration = Duration::from_secs(10);
/// How often the server is asked if it is there. Its own pings are 20 s apart.
const PING_EVERY: Duration = Duration::from_secs(5);

/// What a transmission waits for before giving up (shortened by tests).
#[derive(Debug, Clone, Copy)]
struct Patience {
    /// Without a word from the server, the connection to it is lost: a network that vanished says
    /// nothing
    silence: Duration,
    /// Without a server, and nobody watching: there is no reason to go on capturing
    useless: Duration,
    /// For the server to make the room. From the terminal, however long it takes: a Ctrl+C ends it
    room: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            room: Duration::MAX,
            silence: Duration::from_secs(15),
            useless: Duration::from_secs(600),
        }
    }
}

/// A session with its offer.
type Offered = (String, Session);

/// Starts what gives the frames. What it opens is in [`Held`] from then on.
pub type StartSource = Arc<
    dyn for<'a> Fn(
            &'a Options,
            Outlet,
            &'a EncoderSlot,
            &'a mut Held,
            &'a SharedPanel,
        ) -> BoxFuture<'a, Result<FrameSource, Trouble>>
        + Send
        + Sync,
>;

/// What a transmission has to give back.
#[derive(Default)]
pub struct Held {
    /// The test file's task
    file: Option<JoinHandle<()>>,
    /// The system's dialog, until the capture has what was chosen
    pub dialog: Option<Box<dyn Dialog>>,
    /// The old screen's encoder and the new one's, while one takes the place of the other
    swap: Option<Swap>,
    /// The encoder, with the capture that feeds it
    pub encoder: Option<EncoderThread>,
    sound: Option<SoundThreads>,
    sessions: HashMap<ViewerId, Session>,
    /// A session being created or closed: a task of its own, so that it is not lost halfway
    changing: JoinSet<Option<Offered>>,
    /// The room being asked for: a task of its own, so that one the server made is not lost
    asking: JoinSet<Result<OpenRoom, Trouble>>,
    room: Option<OpenRoom>,
    server: Option<SplitSink<Line, Message>>,
}

pub struct Transmission {
    slot: EncoderSlot,
    /// [`start_source`], or what a test has in its place
    start_source: StartSource,
    ask_screen: AskScreen,
    /// Orders for another screen, and what it is sent with
    screens: Option<mpsc::Receiver<()>>,
    options: Option<Options>,
    source: Option<FrameSource>,
    audio: Option<AudioSource>,
    stun: Option<&'static str>,
    patience: Patience,
    held: Held,
}

impl Transmission {
    pub fn new(slot: EncoderSlot) -> Self {
        Self {
            slot,
            start_source: Arc::new(|options, outlet, slot, held, panel| {
                Box::pin(start_source(options, outlet, slot, held, panel))
            }),
            ask_screen: Arc::new(ask_screen),
            screens: None,
            options: None,
            source: None,
            audio: None,
            stun: Some(STUN_URL),
            patience: Patience::default(),
            held: Held::default(),
        }
    }

    /// One started on the panel, where somebody waits to see what happens.
    pub fn for_panel(slot: EncoderSlot) -> Self {
        let patience = Patience {
            room: Duration::from_secs(20),
            ..Patience::default()
        };
        Self {
            patience,
            ..Self::new(slot)
        }
    }

    /// From now on each order on `screens` asks for another screen.
    pub fn take_orders(&mut self, screens: mpsc::Receiver<()>) {
        self.screens = Some(screens);
    }

    /// Whether [`Self::start`] got as far as having frames to send.
    pub fn has_source(&self) -> bool {
        self.source.is_some()
    }

    /// Starts the source, then the sound. After an error too, [`Self::stop`] gives back what was
    /// started.
    pub async fn start(
        &mut self,
        options: &Options,
        start_audio: Option<StartAudio>,
        panel: &SharedPanel,
    ) -> Result<(), Trouble> {
        // No session listens yet, so the first receiver is dropped: sessions subscribe later
        let (frames, _) = broadcast::channel(FRAME_CHANNEL_CAPACITY);
        let start_source = Arc::clone(&self.start_source);
        let outlet = Outlet {
            frames,
            pressure: QueuePressure::new(),
            skipped: Arc::default(),
            rate_bps: None,
        };
        let source = start_source(options, outlet, &self.slot, &mut self.held, panel).await?;
        self.options = Some(options.clone());
        // Without sound if it cannot start: the video does not depend on it
        if let Some(start) = start_audio {
            match start(source.clock()) {
                Ok((audio, threads)) => {
                    self.audio = Some(audio);
                    self.held.sound = Some(threads);
                }
                Err(e) => eprintln!("audio: {e}: the video goes on, without sound"),
            }
        }
        self.source = Some(source);
        Ok(())
    }

    /// Stops everything, in whatever phase it is, and says what went wrong. The parts end side by
    /// side, each with its own time limit: one that hangs or breaks does not keep the others.
    pub async fn stop(&mut self) -> Vec<String> {
        if let Some(source) = self.source.take() {
            source.ending().begin();
        }
        self.audio = None;
        let Held {
            file,
            dialog,
            swap,
            encoder,
            sound,
            sessions,
            changing,
            asking,
            room,
            server,
        } = std::mem::take(&mut self.held);
        let mut parts = JoinSet::new();
        if let Some(mut encoder) = encoder {
            // With a limit of its own
            parts.spawn(async move { encoder.stop().await });
        }
        if let Some(file) = file {
            file.abort();
            part(&mut parts, "the test file", async move {
                let _ = file.await;
            });
        }
        if let Some(swap) = swap {
            // The encoders' limits
            parts.spawn(swap.stop());
        }
        if let Some(dialog) = dialog {
            part(&mut parts, "the screen's session", dialog.give_up());
        }
        if let Some(sound) = sound {
            parts.spawn(sound.stop());
        }
        for session in sessions.into_values() {
            part(&mut parts, "a viewer's connection", session.close());
        }
        part(&mut parts, "a viewer's connection", close_all(changing));
        let room_limit = match (&room, &server) {
            (Some(_), None) => ROOM_LIMIT_AWAY,
            _ => ROOM_LIMIT,
        };
        parts.spawn(async move {
            // The room first: its viewers hear that it is over, not that the host is away
            let closed = tokio::time::timeout(room_limit, close_room(asking, room))
                .await
                .unwrap_or(false);
            if let Some(mut server) = server {
                let left = PART_LIMIT - ROOM_LIMIT;
                let _ = tokio::time::timeout(left, server.close()).await;
            }
            closed
                .then_some(())
                .ok_or_else(|| ROOM_NOT_CLOSED.to_owned())
        });
        let mut problems = Vec::new();
        while let Some(ended) = parts.join_next().await {
            match ended {
                Ok(Ok(())) => {}
                Ok(Err(problem)) => problems.push(problem),
                // Its message was printed as it happened
                Err(_) => problems.push("a part of the transmission broke as it ended".to_owned()),
            }
        }
        problems
    }

    /// Creates the room and serves viewers until the capture ends, or there is no reason to go on:
    /// the error says why. A server that goes away later is not one: who watches goes on watching,
    /// and this goes back to it, to the same room if it is still there and to a new one if not.
    pub async fn serve(
        &mut self,
        server: &ServerAddr,
        room_secret: Option<&Secret>,
        panel: &SharedPanel,
        panel_url: &str,
    ) -> Result<Infallible, Trouble> {
        let source = self.source.as_ref().ok_or("there is nothing to send")?;
        let audio = self.audio.as_ref();
        let (orders, ask_screen) = (&mut self.screens, &self.ask_screen);
        let Held {
            encoder,
            dialog,
            swap,
            sessions,
            changing,
            asking,
            room: held_room,
            server: to_server,
            ..
        } = &mut self.held;

        panel.lock().unwrap().phase = Phase::Starting(Step::Link);
        let access = Access::new(server)?;
        asking.spawn(access.new_room(room_secret));
        let silent = |why| Trouble::new(Kind::ServerSilent, why);
        let late = |_| silent("Server is not responding: no room in time".to_owned());
        let by = Instant::now().checked_add(self.patience.room);
        let by = by.unwrap_or_else(|| Instant::now() + Duration::from_secs(86_400 * 365));
        let asked = tokio::time::timeout_at(by, asking.join_next());
        let asked = asked.await.map_err(late)?;
        let room = held_room.insert(asked.ok_or("no room")?.map_err(|e| e.to_string())??);
        // The link holds the room id, the only key to the room: shown on the local panel, never
        // written to the terminal or a log
        println!("room created; the viewer link is on the local panel: {panel_url}");
        let line = tokio::time::timeout_at(by, room.connect());
        let line = line.await.map_err(late)?.map_err(|e| match e {
            NoLine::Failed(why) => silent(why),
            NoLine::Over(kind) => over(kind),
            NoLine::Gone => silent("the server does not know the room it just made".to_owned()),
        })?;
        panel.lock().unwrap().phase = Phase::Live {
            viewer_link: room.link(),
            since: std::time::Instant::now(),
        };
        let (sink, stream) = line.split();
        *to_server = Some(sink);
        let mut link = Link::Up(Up::new(stream));
        // Opening the WebSocket again. Dropped with this: only a room has to be given back
        let mut joining: JoinSet<Result<Line, NoLine>> = JoinSet::new();
        let mut names = Names::default();

        // TURN servers from the latest iceServers message, for the next offer (empty: STUN only)
        let mut turn_servers: Vec<common::IceServer> = Vec::new();
        // The sessions' own ICE candidates (trickle). Read only here, at the top of the loop, so a
        // viewer's offer (sent below, in the same pass that creates the session) always goes first.
        let (ice_outbox, mut ice_inbox) = tokio::sync::mpsc::unbounded_channel();
        // Sessions whose connection failed: closed here without waiting for ViewerLeft
        let (failed_outbox, mut failed_inbox) = tokio::sync::mpsc::unbounded_channel();
        let events = SessionEvents {
            ice: ice_outbox,
            failed: failed_outbox,
        };
        // The encoder's rate follows the viewers' links (sources that can change it)
        let mut adaptation = source
            .rate_setter()
            .map(|setter| Adaptation::new(setter, source.pacer_factor()));
        let mut rate_ticks = tokio::time::interval(ADAPTATION_INTERVAL);
        rate_ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut proactive_ticks = tokio::time::interval(proactive_idr::POLL_INTERVAL);
        proactive_ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // So that what only time changes is seen: the panel's count, a silent server
        let mut pulse = tokio::time::interval(Duration::from_secs(1));
        pulse.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Since when there is neither a server nor anybody watching
        let mut useless_since = None;
        // Why it makes no other room for us, if it will not later either: who watches goes on
        let mut refused: Option<Trouble> = None;
        loop {
            // The sessions do not depend on the server, and neither does what follows from them
            if let Some(adaptation) = &mut adaptation {
                adaptation.room(!sessions.is_empty(), source);
            }
            let watching = sessions.values().filter(|s| s.is_open()).count();
            {
                let mut panel = panel.lock().unwrap();
                panel.viewers = watching;
                panel.set_away(matches!(link, Link::Down(_)));
            }
            if watching > 0 || matches!(link, Link::Up(_)) {
                useless_since = None;
            } else if let Some(why) = refused {
                return Err(why);
            } else if useless_since.get_or_insert_with(Instant::now).elapsed()
                >= self.patience.useless
            {
                let why = format!(
                    "no connection to the server for {}, and nobody watching: the capture \
                     stopped. Start again when the server is back",
                    in_words(self.patience.useless)
                );
                return Err(Trouble::new(Kind::ServerGone, why));
            }
            // A rate change the applier's 1 s interval holds back goes out when it ends, not at the
            // next tick (see `RateApplier`)
            let rate_due = adaptation.as_ref().and_then(Adaptation::due);
            let retry_at = link.retry_at();
            let message = tokio::select! {
                message = link.next() => message,
                _ = pulse.tick() => {
                    if let Link::Up(up) = &mut link {
                        if up.heard.elapsed() >= self.patience.silence {
                            lost("it stopped answering", &mut link, to_server, sessions, changing).await;
                        } else if up.pinged.elapsed() >= PING_EVERY {
                            up.pinged = Instant::now();
                            // One that fails is seen by next(), above
                            if let Some(sink) = to_server {
                                let _ = sink.send(Message::Ping(Default::default())).await;
                            }
                        }
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(retry_at.unwrap_or_else(Instant::now)),
                    if retry_at.is_some() => {
                    if let (Link::Down(down), Some(room)) = (&mut link, &*held_room) {
                        down.trying = true;
                        joining.spawn(connect_in_time(room.clone()));
                    }
                    continue;
                }
                Some(joined) = joining.join_next(), if !joining.is_empty() => {
                    match joined.unwrap_or_else(|e| Err(NoLine::Failed(e.to_string()))) {
                        Ok(line) => {
                            let (sink, stream) = line.split();
                            *to_server = Some(sink);
                            link = Link::Up(Up::back(stream, &link));
                            println!("connected to the server again");
                        }
                        Err(NoLine::Gone) => {
                            let creating = access.new_room(room_secret);
                            asking.spawn(async {
                                in_time(creating).await.unwrap_or_else(|late| Err(late.into()))
                            });
                        }
                        Err(NoLine::Over(kind)) => return Err(over(kind)),
                        Err(NoLine::Failed(why)) => link.failed(why),
                    }
                    continue;
                }
                Some(asked) = asking.join_next(), if !asking.is_empty() => {
                    match asked.unwrap_or_else(|e| Err(e.to_string().into())) {
                        Ok(new) => {
                            refused = None;
                            {
                                let mut panel = panel.lock().unwrap();
                                if let Phase::Live { viewer_link, .. } = &mut panel.phase {
                                    *viewer_link = new.link();
                                }
                                panel.link_changes += 1;
                            }
                            println!(
                                "THE LINK CHANGED: the server does not have the room any more, and \
                                 made another. Send the new link, on the local panel: {panel_url}"
                            );
                            // The new room numbers its viewers from 0 again
                            names.forget_all();
                            joining.spawn(connect_in_time(held_room.insert(new).clone()));
                        }
                        Err(why) if why.kind == Kind::Blocked => return Err(why),
                        Err(why) => {
                            link.failed(why.detail.clone());
                            refused = why.kind.is_final().then_some(why);
                        }
                    }
                    continue;
                }
                _ = rate_ticks.tick(), if adaptation.is_some() => {
                    if let Some(adaptation) = &mut adaptation {
                        adaptation.tick(sessions, source);
                    }
                    continue;
                }
                _ = proactive_ticks.tick(), if adaptation.is_some() && !sessions.is_empty() => {
                    if let Some(adaptation) = &mut adaptation {
                        adaptation.poll_proactive(sessions, source);
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(rate_due.unwrap_or_else(Instant::now)),
                    if rate_due.is_some() => {
                    if let Some(adaptation) = &mut adaptation {
                        adaptation.retry(source);
                    }
                    continue;
                }
                Some(own) = failed_inbox.recv() => {
                    if let Some(session) = sessions.remove(&own) {
                        close_session(session, changing).await;
                        println!(
                            "a viewer's connection failed: session closed; active sessions: {}",
                            sessions.len()
                        );
                    }
                    continue;
                }
                Some((own, signal)) = ice_inbox.recv() => {
                    // A viewer that left gets nothing more. Never printed: candidates carry IPs
                    if !sessions.contains_key(&own) {
                        continue;
                    }
                    let Some(to) = names.on_server(own) else { continue };
                    if !tell(to_server, to, signal).await {
                        lost("it closed", &mut link, to_server, sessions, changing).await;
                    }
                    continue;
                }
                () = switching::asked(orders) => {
                    if dialog.is_none() && swap.is_none() {
                        let options = self.options.as_ref().ok_or("there is nothing to change")?;
                        match ask_screen(options) {
                            Ok(asking) => *dialog = Some(asking),
                            Err(why) => stays(&why, panel),
                        }
                    }
                    continue;
                }
                chosen = switching::answer(dialog) => {
                    *dialog = None;
                    match chosen {
                        Ok(new) => {
                            println!("another screen was chosen: the encoder of this one stops first");
                            panel.lock().unwrap().switching = Switching::Changing;
                            source.unplug();
                            let slot = self.slot.clone();
                            *swap = Some(Swap::start(encoder.take(), new, slot, source.outlet()));
                        }
                        Err(why) => stays(&why, panel),
                    }
                    continue;
                }
                swapped = switching::swapped(swap) => {
                    *swap = None;
                    *encoder = swapped.encoder;
                    let new = swapped.source.map_err(|why| {
                        let kind = match why.kind {
                            Kind::EncoderStuck | Kind::SharingEnded => why.kind,
                            _ => Kind::NewScreen,
                        };
                        Trouble::new(kind, format!("the other screen: {why}"))
                    })?;
                    source.plug_in(&new);
                    panel.lock().unwrap().switching = Switching::No;
                    println!("the other screen is on");
                    continue;
                }
                why = capture_ended(encoder) => {
                    return Err(Trouble::new(why.kind, format!("screen capture ended: {why}")));
                }
            };
            let text = match message {
                Ok(Message::Text(text)) => text,
                Ok(_) => continue,
                Err(why) if why == common::CLOSE_ENDED.1 => return Err(over(Kind::RoomEnded)),
                Err(why) if why == common::CLOSE_BLOCKED.1 => return Err(over(Kind::Blocked)),
                Err(why) => {
                    lost(&why, &mut link, to_server, sessions, changing).await;
                    continue;
                }
            };

            let Ok(msg) = serde_json::from_str::<ServerToHost>(&text) else {
                continue;
            };
            // Who to call, now that the message is dealt with
            let mut arrivals = Vec::new();
            match msg {
                // Credentials for the next viewer's peer connection; never printed
                ServerToHost::IceServers { servers } => turn_servers = servers,
                ServerToHost::SignalFromViewer { from, message } => {
                    if let Some(session) = names.own(from).and_then(|own| sessions.get_mut(&own)) {
                        handle_viewer_signal(message, session).await;
                    }
                }
                ServerToHost::ViewerJoined { viewer_id, call } => arrivals.push((viewer_id, call)),
                ServerToHost::ViewerLeft { viewer_id, lost } => {
                    if let Some(own) = names.remove(viewer_id) {
                        viewer_left(own, lost, sessions, changing).await;
                    }
                    println!("active sessions: {}", sessions.len());
                }
                ServerToHost::ViewerList { viewers, calls } => {
                    arrivals = names.sort_out(viewers, calls, sessions);
                }
                // Arrives as a WebSocket close frame, not as this message
                ServerToHost::RoomExpired => {}
            }

            for (viewer_id, call) in arrivals {
                // Whoever comes back has one session: the one it had, or else a new one
                if let Some(call) = call
                    && let Some(own) = of_call(sessions, &call)
                {
                    let session = &sessions[&own];
                    if call.live && session.is_connected() {
                        session.set_alone(false);
                        names.insert(viewer_id, own);
                        println!("a viewer is back, with the video it had");
                        continue;
                    }
                    names.forget(own);
                    viewer_left(own, false, sessions, changing).await;
                }
                if let Some(adaptation) = &mut adaptation {
                    adaptation.viewer_joining(source);
                }
                // Before the session subscribes, while the encoder may still be idle
                source.viewer_joining();
                let own = names.number(viewer_id);
                let Some(offer) = start_session(
                    own,
                    sessions,
                    changing,
                    source,
                    audio,
                    self.stun,
                    &turn_servers,
                    &events,
                )
                .await
                else {
                    continue;
                };
                if !tell(to_server, viewer_id, offer).await {
                    lost("it closed", &mut link, to_server, sessions, changing).await;
                    break;
                }
                if let Some(session) = sessions.get(&own) {
                    handshake::mark(&session.handshake, handshake::Phase::OfferSent);
                }
            }
        }
    }
}

/// The server's last word on a room.
fn over(kind: Kind) -> Trouble {
    let why = match kind {
        Kind::Blocked => "the server blocked this address",
        _ => "the server's administrator ended the transmission",
    };
    Trouble::new(kind, why)
}

/// The host's connection to the server.
enum Link {
    Up(Up),
    Down(Down),
}

struct Up {
    stream: SplitStream<Line>,
    /// When it last said anything
    heard: Instant,
    pinged: Instant,
    since: Instant,
    /// Before the first attempt, if it is lost too soon (see [`Link::down`])
    wait: Duration,
}

impl Up {
    fn new(stream: SplitStream<Line>) -> Self {
        let now = Instant::now();
        Self {
            stream,
            heard: now,
            pinged: now,
            since: now,
            wait: Duration::ZERO,
        }
    }

    /// After `link` was down.
    fn back(stream: SplitStream<Line>, link: &Link) -> Self {
        let wait = match link {
            Link::Up(up) => up.wait,
            Link::Down(down) => down.wait,
        };
        Self {
            wait,
            ..Self::new(stream)
        }
    }
}

struct Down {
    /// When to try, unless an attempt is being made
    at: Instant,
    trying: bool,
    /// What the last wait was
    wait: Duration,
    /// Why the last attempt failed, as told in the terminal
    told: Option<String>,
}

impl Link {
    /// The server's next message, or why there will be none. Never while it is down.
    async fn next(&mut self) -> Result<Message, String> {
        let Self::Up(up) = self else {
            return std::future::pending().await;
        };
        let message = match up.stream.next().await {
            Some(Ok(Message::Close(Some(frame)))) if !frame.reason.is_empty() => {
                Err(frame.reason.to_string())
            }
            Some(Ok(Message::Close(_))) | None => Err("it closed".to_owned()),
            Some(Ok(message)) => Ok(message),
            Some(Err(e)) => Err(e.to_string()),
        };
        up.heard = Instant::now();
        message
    }

    /// When to try to get back; `None` while there is nothing to wait for.
    fn retry_at(&self) -> Option<Instant> {
        match self {
            Self::Down(down) if !down.trying => Some(down.at),
            _ => None,
        }
    }

    /// The connection was lost. At once to the first attempt, unless this one did not last: then as
    /// if the attempt that made it had failed.
    fn down(&mut self) {
        let Self::Up(up) = self else { return };
        let wait = if up.since.elapsed() >= LONGEST_WAIT {
            Duration::ZERO
        } else {
            next_wait(up.wait)
        };
        *self = Self::Down(Down {
            at: Instant::now() + wait,
            trying: false,
            wait,
            told: None,
        });
    }

    /// An attempt failed: another after a longer wait.
    fn failed(&mut self, why: String) {
        let Self::Down(down) = self else { return };
        down.wait = next_wait(down.wait);
        down.at = Instant::now() + down.wait;
        down.trying = false;
        if down.told.as_ref() != Some(&why) {
            println!("still no server ({why}): trying again");
            down.told = Some(why);
        }
    }
}

fn next_wait(wait: Duration) -> Duration {
    (wait * 2).clamp(Duration::from_secs(1), LONGEST_WAIT)
}

/// The step's result, or that it took too long.
async fn in_time<T>(step: impl Future<Output = T>) -> Result<T, String> {
    tokio::time::timeout(STEP_LIMIT, step)
        .await
        .map_err(|_| "it does not answer".to_owned())
}

async fn connect_in_time(room: OpenRoom) -> Result<Line, NoLine> {
    in_time(room.connect())
        .await
        .unwrap_or_else(|late| Err(NoLine::Failed(late)))
}

/// The server is away. Who watches goes on watching: that does not go through it. Who had not
/// answered the offer cannot any more.
async fn lost(
    why: &str,
    link: &mut Link,
    to_server: &mut Option<SplitSink<Line, Message>>,
    sessions: &mut HashMap<ViewerId, Session>,
    changing: &mut JoinSet<Option<Offered>>,
) {
    *to_server = None;
    link.down();
    let all: Vec<ViewerId> = sessions.keys().copied().collect();
    for own in all {
        viewer_left(own, true, sessions, changing).await;
    }
    println!(
        "the connection to the server was lost ({why}): {} watching, and nothing changes for them; \
         trying to get back",
        sessions.len()
    );
}

/// The viewer's WebSocket ended. If it was only `lost`, a session that has its answer goes on for
/// as long as its connection does.
async fn viewer_left(
    own: ViewerId,
    lost: bool,
    sessions: &mut HashMap<ViewerId, Session>,
    changing: &mut JoinSet<Option<Offered>>,
) {
    match sessions.get(&own) {
        Some(session) if lost && session.answered => session.set_alone(true),
        Some(_) => {
            if let Some(session) = sessions.remove(&own) {
                close_session(session, changing).await;
            }
        }
        None => {}
    }
}

/// The session that a viewer had by its `call`.
fn of_call(sessions: &HashMap<ViewerId, Session>, call: &Call) -> Option<ViewerId> {
    let mut all = sessions.iter();
    all.find(|(_, session)| session.call == call.id)
        .map(|(own, _)| *own)
}

/// The sessions' own numbers, by the numbers the server gives their viewers. The server's change
/// when a viewer comes back, and start again with a new room; ours are never used twice, so the
/// rate controller sees the same viewer all along.
#[derive(Default)]
struct Names {
    own: HashMap<ViewerId, ViewerId>,
    next: u32,
}

impl Names {
    fn own(&self, on_server: ViewerId) -> Option<ViewerId> {
        self.own.get(&on_server).copied()
    }

    fn on_server(&self, own: ViewerId) -> Option<ViewerId> {
        let mut all = self.own.iter();
        all.find(|(_, o)| **o == own)
            .map(|(on_server, _)| *on_server)
    }

    /// A number for a new session.
    fn number(&mut self, on_server: ViewerId) -> ViewerId {
        let own = ViewerId(self.next);
        self.next += 1;
        self.own.insert(on_server, own);
        own
    }

    /// The session goes by this name now, and no other.
    fn insert(&mut self, on_server: ViewerId, own: ViewerId) {
        self.forget(own);
        self.own.insert(on_server, own);
    }

    fn remove(&mut self, on_server: ViewerId) -> Option<ViewerId> {
        self.own.remove(&on_server)
    }

    fn forget(&mut self, own: ViewerId) {
        self.own.retain(|_, o| *o != own);
    }

    fn forget_all(&mut self) {
        self.own.clear();
    }

    /// Who is in the room as the host comes back to it. Gives the ones to call: the new ones, and
    /// the ones whose connection is not up. The others have what they need.
    fn sort_out(
        &mut self,
        viewers: Vec<ViewerId>,
        calls: Option<Vec<(ViewerId, Call)>>,
        sessions: &HashMap<ViewerId, Session>,
    ) -> Vec<(ViewerId, Option<Call>)> {
        let here: HashSet<ViewerId> = viewers.iter().copied().collect();
        self.own.retain(|on_server, _| here.contains(on_server));
        // Without calls the server is an old one, and its pages dropped the video
        let keep = calls.is_some();
        let mut calls: HashMap<ViewerId, Call> = calls.unwrap_or_default().into_iter().collect();
        let mut arrivals = Vec::new();
        for viewer in viewers {
            let call = match self.own(viewer).and_then(|own| sessions.get(&own)) {
                Some(session) if keep && session.is_connected() => {
                    session.set_alone(false);
                    continue;
                }
                // What it had is closed first, as for one who comes back without it
                Some(session) => Some(Call {
                    id: session.call.clone(),
                    live: false,
                }),
                None => calls.remove(&viewer),
            };
            arrivals.push((viewer, call));
        }
        arrivals
    }
}

/// A length of time for the terminal.
fn in_words(time: Duration) -> String {
    match time.as_secs() {
        secs if secs >= 60 => format!("{} minutes", secs / 60),
        secs => format!("{secs} s"),
    }
}

/// Sends a message to a viewer, by its number on the server. False if there is no way to.
async fn tell(
    to_server: &mut Option<SplitSink<Line, Message>>,
    to: ViewerId,
    message: SignalMessage,
) -> bool {
    let message = HostToServer::SignalToViewer { to, message };
    let (Some(sink), Ok(json)) = (to_server, serde_json::to_string(&message)) else {
        return false;
    };
    sink.send(Message::Text(json.into())).await.is_ok()
}

/// The program's end: stops everything, and waits for the encoder however long it takes. From
/// `again` on (another signal: it says so) nothing else is waited for, and the encoder has what is left of
/// [`STOP_LIMIT`] since this began: a healthy one ends its frame, and only one that hangs is left
/// running. The error says that it was.
pub async fn stop_before_exit(
    mut transmission: Transmission,
    again: impl Future<Output = String>,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + STOP_LIMIT;
    let encoder = transmission.slot.clone();
    let stopped = async {
        for problem in transmission.stop().await {
            eprintln!("{problem}");
        }
        encoder.free().await;
    };
    let why = tokio::select! {
        () = stopped => return Ok(()),
        why = again => why,
    };
    // Whatever was not told to stop yet is, here
    drop(transmission);
    if encoder.is_free() {
        eprintln!("{why}: exiting without waiting for the rest");
        return Ok(());
    }
    eprintln!("{why}: waiting only for the encoder");
    tokio::time::timeout_at(deadline, encoder.free())
        .await
        .map_err(|_| {
            format!(
                "the encoder did not stop within {} s: exiting with it stuck. If the next \
                 transmission does not start, restart the PC",
                STOP_LIMIT.as_secs()
            )
        })
}

/// Runs the end of one part of the transmission, for [`PART_LIMIT`] at most.
fn part(
    parts: &mut JoinSet<Result<(), String>>,
    what: &'static str,
    end: impl Future<Output = ()> + Send + 'static,
) {
    parts.spawn(async move {
        tokio::time::timeout(PART_LIMIT, end)
            .await
            .map_err(|_| format!("{what} did not close in time"))
    });
}

pub const ROOM_NOT_CLOSED: &str = "the server did not confirm that the room is closed: its link may stay \
                               open for some minutes, without a picture";

/// Closes the room, the one still being asked for too. False if it may still be there.
async fn close_room(
    mut asking: JoinSet<Result<OpenRoom, Trouble>>,
    mut room: Option<OpenRoom>,
) -> bool {
    while let Some(asked) = asking.join_next().await {
        room = asked.ok().and_then(Result::ok);
    }
    match room {
        Some(room) => room.close().await,
        None => true,
    }
}

/// Waits for what was being created or closed, and closes what comes out of it.
async fn close_all(mut changing: JoinSet<Option<Offered>>) {
    while let Some(done) = changing.join_next().await {
        if let Ok(Some((_, session))) = done {
            session.close().await;
        }
    }
}

/// Resolves only if the capture ended on its own (the user stopped sharing, or an error), with the
/// reason.
async fn capture_ended(encoder: &mut Option<EncoderThread>) -> Trouble {
    match encoder {
        Some(encoder) if encoder.ends_all => match encoder.ended().await {
            Ok(()) => Trouble::new(Kind::Capture, "the screen capture stopped"),
            Err(e) => e,
        },
        _ => std::future::pending().await,
    }
}

/// No other screen: the one on the air goes on.
fn stays(why: &Trouble, panel: &SharedPanel) {
    let cancelled = why.kind == Kind::Cancelled;
    if cancelled {
        println!("no other screen was chosen: this one goes on");
    } else {
        eprintln!("no other screen: {why}: this one goes on");
    }
    panel.lock().unwrap().switching = if cancelled {
        Switching::No
    } else {
        Switching::Failed
    };
}

/// The system's dialog for another screen, with nothing remembered.
fn ask_screen(options: &Options) -> Result<Box<dyn Dialog>, Trouble> {
    #[cfg(feature = "screen")]
    {
        let mode = options.mode.ok_or("no mode was chosen")?;
        crate::screen::ask(screen_settings(options, mode), crate::screen::Which::Asked)
    }
    #[cfg(not(feature = "screen"))]
    {
        let _ = options;
        Err("this build has no screen capture".into())
    }
}

#[cfg(feature = "screen")]
fn screen_settings(options: &Options, mode: crate::mode::Mode) -> crate::screen::Settings {
    crate::screen::Settings {
        mode,
        gop_seconds: options
            .gop_seconds
            .unwrap_or(crate::screen::SCREEN_GOP_SECONDS),
        rate_control: options.rate_control(),
        pacer_factor: options.pacer_factor(),
        allow_unsafe_kernel: options.allow_unsafe_kernel,
        may_change: options.panel,
    }
}

/// Starts the chosen frame source publishing on `outlet`.
async fn start_source(
    options: &Options,
    outlet: Outlet,
    slot: &EncoderSlot,
    held: &mut Held,
    panel: &SharedPanel,
) -> Result<FrameSource, Trouble> {
    match options.source {
        SourceKind::File => {
            let frames = outlet.frames;
            held.file = Some(start_test_source(
                frames.clone(),
                TEST_VIDEO_PATH.to_owned(),
            ));
            Ok(FrameSource::new(frames, None, TEST_VIDEO_H264_LEVEL))
        }
        #[cfg(feature = "vaapi")]
        SourceKind::VaapiTest => {
            let gop = options
                .gop_seconds
                .unwrap_or(crate::video::VAAPI_TEST_GOP_SECONDS);
            let (source, encoder) = crate::video::start_vaapi_test_source(
                slot,
                outlet.frames,
                gop,
                options.rate_control(),
                options.pacer_factor(),
                options.allow_unsafe_kernel,
            )
            .await?;
            held.encoder = Some(encoder);
            Ok(source)
        }
        #[cfg(not(feature = "vaapi"))]
        SourceKind::VaapiTest => {
            drop((outlet, slot, held, panel));
            Err("this build has no VA-API support; rebuild with --features vaapi".into())
        }
        #[cfg(feature = "screen")]
        SourceKind::Screen => {
            // Before the portal's dialog
            let mode = match options.mode {
                Some(mode) => mode,
                None => crate::mode::ask().await?,
            };
            let which = if options.panel {
                crate::screen::Which::Asked
            } else {
                crate::screen::Which::Remembered {
                    forget: options.forget_screen,
                }
            };
            let settings = screen_settings(options, mode);
            crate::screen::start_screen_source(settings, which, slot, held, outlet, panel).await
        }
        #[cfg(not(feature = "screen"))]
        SourceKind::Screen => {
            drop((outlet, slot, held, panel));
            Err("this build has no screen capture; rebuild with --features screen".into())
        }
    }
}

/// Passes a viewer's answer or ICE candidate to its session.
async fn handle_viewer_signal(message: SignalMessage, session: &mut Session) {
    match message {
        SignalMessage::Answer { sdp } => session.apply_answer(&sdp).await,
        SignalMessage::Ice {
            candidate,
            sdp_mid,
            sdp_mline_index,
            username_fragment,
        } => {
            let init = RTCIceCandidateInit {
                candidate,
                sdp_mid,
                sdp_mline_index,
                username_fragment,
                ..Default::default()
            };
            session.add_remote_candidate(init).await;
        }
        SignalMessage::Offer { .. } => {}
    }
}

/// Closes a session taken out of the map (the viewer left, or its connection failed).
async fn close_session(session: Session, changing: &mut JoinSet<Option<Offered>>) {
    changing.spawn(async move {
        session.close().await;
        None
    });
    changing.join_next().await;
}

/// Creates session `own` for a new viewer and returns the offer to send to it.
#[allow(clippy::too_many_arguments)]
async fn start_session(
    own: ViewerId,
    sessions: &mut HashMap<ViewerId, Session>,
    changing: &mut JoinSet<Option<Offered>>,
    source: &FrameSource,
    audio: Option<&AudioSource>,
    stun: Option<&'static str>,
    turn_servers: &[common::IceServer],
    events: &SessionEvents,
) -> Option<SignalMessage> {
    let (source, audio, events) = (source.clone(), audio.cloned(), events.clone());
    let turn_servers = turn_servers.to_vec();
    changing.spawn(async move {
        make_offer(source, audio, stun, &turn_servers, own, events)
            .await
            .ok()
    });
    // Why not is not printed: WebRTC errors can quote the SDP
    let Some(Ok(Some((sdp, session)))) = changing.join_next().await else {
        eprintln!("could not create the offer for a viewer");
        return None;
    };

    sessions.insert(own, session);
    println!("active sessions: {}", sessions.len());
    Some(SignalMessage::Offer { sdp })
}

#[cfg(test)]
mod tests;
