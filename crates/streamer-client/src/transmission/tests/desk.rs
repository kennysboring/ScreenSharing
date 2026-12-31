//! Transmissions commanded from the panel, with a portal, an encoder and a server made up here.

use super::*;
use crate::{
    desk::{Access, Act, Alone, Choice, Closed, Desk, Remote},
    encoder_slot::EncoderThread,
    log_file::Known,
    mode::Mode,
    panel::{Pages, Panel, Switching},
    settings::{Settings, tests::Folder},
};
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc::Sender;

/// What stands for the screen in the transmissions of a test.
struct Studio {
    /// The clock of every frame, whichever the encoder
    clock: Instant,
    /// Encoders started, in all
    started: AtomicUsize,
    /// Encoders running now, and the most there were at once
    running: AtomicUsize,
    most: AtomicUsize,
    /// The encoder does not end when it is told to, until this is false again
    hangs: AtomicBool,
    /// Ends the capture that runs, as if by itself
    end: Mutex<Option<oneshot::Sender<Trouble>>>,
    /// The screen is asked for at the start, as the portal does: the answer comes through `choose`
    asks: AtomicBool,
    choose: Mutex<Option<oneshot::Sender<Result<(), Trouble>>>>,
    /// Dialogs on the desktop now, and screens chosen that nothing captures yet
    dialogs: AtomicUsize,
    sessions: AtomicUsize,
    /// The next capture never has a picture
    blank: AtomicBool,
    /// Its rate can be set: what each encoder began with and was told, by its number
    adapts: AtomicBool,
    rates: Mutex<Vec<(usize, u32)>>,
}

impl Default for Studio {
    fn default() -> Self {
        Self {
            clock: Instant::now(),
            started: AtomicUsize::default(),
            running: AtomicUsize::default(),
            most: AtomicUsize::default(),
            hangs: AtomicBool::default(),
            end: Mutex::default(),
            asks: AtomicBool::default(),
            choose: Mutex::default(),
            dialogs: AtomicUsize::default(),
            sessions: AtomicUsize::default(),
            blank: AtomicBool::default(),
            adapts: AtomicBool::default(),
            rates: Mutex::default(),
        }
    }
}

const CEILING_BPS: u32 = 6_000_000;

/// A dialog on the desktop. As with the portal's, only who gives it up closes it.
struct Asking {
    studio: Arc<Studio>,
    answer: oneshot::Receiver<Result<(), Trouble>>,
}

/// A screen chosen in it.
struct Screen(Arc<Studio>);

impl Dialog for Asking {
    fn chosen(&mut self) -> BoxFuture<'_, Result<Box<dyn Chosen>, Trouble>> {
        Box::pin(async {
            let answer = (&mut self.answer).await.expect("an answer");
            self.studio.dialogs.fetch_sub(1, Ordering::SeqCst);
            answer?;
            self.studio.sessions.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Screen(Arc::clone(&self.studio))) as Box<dyn Chosen>)
        })
    }

    fn give_up(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            self.studio.dialogs.fetch_sub(1, Ordering::SeqCst);
        })
    }
}

impl Chosen for Screen {
    fn open(
        self: Box<Self>,
        permit: crate::encoder_slot::EncoderPermit,
        slot: &EncoderSlot,
        outlet: Outlet,
    ) -> Result<Opened, Trouble> {
        let studio = self.0;
        studio.sessions.fetch_sub(1, Ordering::SeqCst);
        let number = studio.started.fetch_add(1, Ordering::SeqCst);
        let begins_at = outlet.rate_bps.unwrap_or(CEILING_BPS);
        studio.rates.lock().unwrap().push((number, begins_at));
        let mut source = FrameSource::new(outlet.frames, None, TEST_VIDEO_H264_LEVEL)
            .with_clock(crate::video::clock_since(studio.clock))
            .with_backpressure(outlet.pressure, outlet.skipped);
        if studio.adapts.load(Ordering::Relaxed) {
            let told = Arc::clone(&studio);
            source = source
                .with_pacing(Some(CEILING_BPS), 30, 1.3)
                .with_rate_setter(crate::video::RateSetter {
                    ceiling_bps: CEILING_BPS,
                    set: Arc::new(move |bps| told.rates.lock().unwrap().push((number, bps))),
                });
        }
        let encoder = studio.encoder(permit, slot, source.clone());
        let blank = studio.blank.swap(false, Ordering::Relaxed);
        let (running, begun) = (Arc::clone(&studio), AtomicUsize::new(0));
        let ready = Box::pin(async move {
            if !blank {
                return Some(source);
            }
            // Until it ends, as when the real thread drops what would tell the size
            while begun.load(Ordering::SeqCst) == 0 || running.running.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
                begun.fetch_max(running.running.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            None
        });
        Ok(Opened { encoder, ready })
    }

    fn give_back(self: Box<Self>) -> BoxFuture<'static, ()> {
        self.0.sessions.fetch_sub(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

impl Studio {
    fn ask(self: &Arc<Self>) -> Box<dyn Dialog> {
        self.dialogs.fetch_add(1, Ordering::SeqCst);
        let (choose, answer) = oneshot::channel();
        *self.choose.lock().unwrap() = Some(choose);
        let studio = Arc::clone(self);
        Box::new(Asking { studio, answer })
    }

    async fn start(
        self: Arc<Self>,
        outlet: Outlet,
        slot: &EncoderSlot,
        held: &mut Held,
        panel: &SharedPanel,
    ) -> Result<FrameSource, Trouble> {
        let permit = slot.take().await?;
        let chosen: Box<dyn Chosen> = if self.asks.load(Ordering::Relaxed) {
            panel.lock().unwrap().phase = Phase::Starting(Step::Screen);
            let chosen = held.dialog.insert(self.ask()).chosen().await;
            held.dialog = None;
            chosen?
        } else {
            self.sessions.fetch_add(1, Ordering::SeqCst);
            Box::new(Screen(Arc::clone(&self)))
        };
        panel.lock().unwrap().phase = Phase::Starting(Step::Image);
        let opened = chosen.open(permit, slot, outlet)?;
        picture(held.encoder.insert(opened.encoder), opened.ready).await
    }

    /// Nothing on the desktop, and nothing captured.
    fn assert_clean(&self, what: &str) {
        let left = [&self.dialogs, &self.sessions, &self.running];
        let left = left.map(|count| count.load(Ordering::SeqCst));
        assert_eq!(left, [0; 3], "{what}: dialogs, sessions, encoders");
        assert!(self.most.load(Ordering::SeqCst) <= 1, "{what}: two at once");
    }

    /// A thread that sends keyframes until it is told to end.
    fn encoder(
        self: &Arc<Self>,
        permit: crate::encoder_slot::EncoderPermit,
        slot: &EncoderSlot,
        source: FrameSource,
    ) -> EncoderThread {
        let joiner = crate::encoder_slot::Joiner::start(permit).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (told, studio) = (Arc::clone(&stop), Arc::clone(self));
        let thread = std::thread::spawn(move || {
            let running = studio.running.fetch_add(1, Ordering::SeqCst) + 1;
            studio.most.fetch_max(running, Ordering::SeqCst);
            while !told.load(Ordering::Relaxed) || studio.hangs.load(Ordering::Relaxed) {
                for nal in [0x67, 0x68, 0x65] {
                    source.send_for_test(nal, studio.clock.elapsed());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            studio.running.fetch_sub(1, Ordering::SeqCst);
        });
        let joined = joiner.watch(thread);
        let (end, ends) = oneshot::channel::<Trouble>();
        *self.end.lock().unwrap() = Some(end);
        let (ended_tx, ended) = oneshot::channel();
        let ask = Arc::clone(&stop);
        tokio::spawn(async move {
            let mut joined = joined;
            let mut outcome = Ok(());
            tokio::select! {
                _ = &mut joined => {}
                Ok(why) = ends => {
                    ask.store(true, Ordering::Relaxed);
                    let _ = joined.await;
                    outcome = Err(why);
                }
            }
            let _ = ended_tx.send(outcome);
        });
        let ask = move || stop.store(true, Ordering::Relaxed);
        EncoderThread::new(ask, ended, slot.clone())
    }
}

/// A desk at work in a task of its own.
struct AtWork {
    remote: Remote,
    panel: SharedPanel,
    slot: EncoderSlot,
    studio: Arc<Studio>,
    signals: Sender<&'static str>,
    desk: JoinHandle<(Closed, Transmission)>,
}

const CHOICE: Choice = Choice {
    mode: Mode::Game,
    sound: false,
};
const LIMIT: Duration = Duration::from_secs(10);

impl AtWork {
    fn new(server: &Server) -> Self {
        Self::with_sound(server, None)
    }

    fn with_sound(server: &Server, start_audio: Option<StartAudio>) -> Self {
        let access = Access::Given(server.address.clone(), Some(secret()));
        Self::opened(access, None, start_audio)
    }

    fn opened(access: Access, alone: Option<Alone>, start_audio: Option<StartAudio>) -> Self {
        let panel = panel::at_desk(start_audio.is_some(), false);
        let studio = Arc::<Studio>::default();
        let (mut desk, remote) = Desk::new(
            options(&["--panel", "--source", "file"]),
            start_audio,
            access,
            Arc::clone(&panel),
            "the panel".to_owned(),
        );
        desk.alone = alone;
        let making = Arc::clone(&studio);
        desk.make = Box::new(move |slot| {
            let (studio, asking) = (Arc::clone(&making), Arc::clone(&making));
            Transmission {
                stun: None,
                start_source: Arc::new(move |_, outlet, slot, held, panel| {
                    Box::pin(Arc::clone(&studio).start(outlet, slot, held, panel))
                }),
                ask_screen: Arc::new(move |_| Ok(asking.ask())),
                ..Transmission::for_panel(slot)
            }
        });
        let slot = desk.slot.clone();
        let (signals, mut heard) = tokio::sync::mpsc::channel(4);
        let desk = tokio::spawn(async move {
            let closed = desk.run(&mut heard).await;
            (closed, desk.into_transmission())
        });
        Self {
            remote,
            panel,
            slot,
            studio,
            signals,
            desk,
        }
    }

    fn turn(&self) -> u64 {
        self.panel.lock().unwrap().turn
    }

    async fn order(&self, act: Act) -> bool {
        self.remote.order(self.turn(), act).await.expect("a desk")
    }

    async fn until(&self, what: &str, is: impl Fn(&Panel) -> bool) {
        wait_until(what, LIMIT, || is(&self.panel.lock().unwrap())).await;
    }

    async fn idle(&self) {
        self.until("idle", |panel| matches!(panel.phase, Phase::Idle { .. }))
            .await;
    }

    /// Somebody watches.
    async fn watched(&self) {
        self.until("someone watching", |panel| panel.viewers == 1)
            .await;
    }

    /// How a transmission that ended on its own is told.
    async fn ended(&self) -> (Kind, String) {
        let ended = |panel: &Panel| matches!(panel.phase, Phase::Ended { .. });
        self.until("its end", ended).await;
        match &self.panel.lock().unwrap().phase {
            Phase::Ended { kind, detail } => (*kind, detail.clone()),
            other => panic!("{other:?}"),
        }
    }

    /// Answers the dialog, once it is there.
    async fn choose(&self, answer: Result<(), Trouble>) {
        let there = || self.studio.choose.lock().unwrap().is_some();
        wait_until("the dialog", LIMIT, there).await;
        let choose = self.studio.choose.lock().unwrap().take().unwrap();
        let _ = choose.send(answer);
    }

    /// The capture ends on its own.
    fn end_capture(&self, why: Trouble) {
        let end = self.studio.end.lock().unwrap().take().unwrap();
        end.send(why).unwrap();
    }

    /// The program's end, as `main` does it.
    async fn close(self) -> Closed {
        let (closed, transmission) = tokio::time::timeout(LIMIT, self.desk)
            .await
            .expect("it closes")
            .unwrap();
        let never = std::future::pending();
        assert_eq!(stop_before_exit(transmission, never).await, Ok(()));
        closed
    }
}

fn is_live(panel: &Panel) -> bool {
    matches!(panel.phase, Phase::Live { .. })
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_double_click_and_two_tabs_make_one_transmission() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    // Four clicks of pages that show the same
    let start = || desk.remote.order(0, Act::Start(CHOICE));
    let (a, b, c, d) = tokio::join!(start(), start(), start(), start());
    let taken = [a, b, c, d];
    assert_eq!(taken.iter().filter(|t| **t == Some(true)).count(), 1);
    assert!(taken.iter().all(Option::is_some), "all answered");
    desk.watched().await;
    // One that saw nothing of it yet, and one that did
    assert_eq!(start().await, Some(false));
    assert!(!desk.order(Act::Start(CHOICE)).await);
    assert_eq!(
        desk.panel.lock().unwrap().desk.as_ref().unwrap().choice,
        CHOICE
    );
    // Stop is as good from any, and only once
    let turn = desk.turn();
    let stop = || desk.remote.order(turn, Act::Stop);
    let (a, b) = tokio::join!(stop(), stop());
    assert_eq!((a, b), (Some(true), Some(false)));
    desk.idle().await;
    assert_eq!(desk.studio.started.load(Ordering::Relaxed), 1);
    assert_eq!(server.seen.made.load(Ordering::Relaxed), 1);
    assert_eq!(server.rooms(), 0);
    // A stop that comes late does not stop the next
    assert!(desk.order(Act::Start(CHOICE)).await);
    assert_eq!(stop().await, Some(false));
    desk.watched().await;
    assert!(desk.order(Act::Stop).await);
    desk.idle().await;
    assert_eq!(desk.studio.most.load(Ordering::SeqCst), 1);
}

/// The second click of a double one, after a start that is already over.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_about_what_is_over_starts_nothing() {
    let server = Server::new(Until::Asked);
    let desk = AtWork::new(&server);
    let turn = desk.turn();
    assert!(desk.order(Act::Start(CHOICE)).await);
    let asking = |panel: &Panel| matches!(panel.phase, Phase::Starting(Step::Link));
    desk.until("the room asked for", asking).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(desk.order(Act::Stop).await);
    desk.idle().await;
    let late = desk.remote.order(turn, Act::Start(CHOICE)).await;
    assert_eq!(late, Some(false));
    assert_eq!(desk.studio.started.load(Ordering::Relaxed), 1);
    // The server never said whether there is a room
    let left = |panel: &Panel| matches!(panel.phase, Phase::Idle { room_left: true });
    desk.until("the room that may be left", left).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_closing_while_it_transmits_needs_a_yes() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    let quit = |confirmed| Act::Quit { confirmed };
    let turn = desk.turn();
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.watched().await;
    assert!(!desk.order(quit(false)).await);
    // A yes to another transmission is none to this one
    assert_eq!(desk.remote.order(turn, quit(true)).await, Some(false));
    assert!(is_live(&desk.panel.lock().unwrap()), "it goes on");
    assert!(desk.order(quit(true)).await);
    assert!(matches!(desk.panel.lock().unwrap().phase, Phase::Closing));
    let slot = desk.slot.clone();
    assert_eq!(desk.close().await, Closed::Panel);
    assert!(slot.is_free());
    assert_eq!(server.rooms(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_closing_asks_nothing_without_a_transmission() {
    let server = Server::new(Until::Asked);
    for starting in [false, true] {
        let desk = AtWork::new(&server);
        if starting {
            assert!(desk.order(Act::Start(CHOICE)).await);
        }
        assert!(desk.order(Act::Quit { confirmed: false }).await);
        assert_eq!(desk.close().await, Closed::Panel);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_signal_closes_it_in_any_state() {
    let server = Server::new(Until::Watched);
    for state in ["idle", "live", "stopping"] {
        let desk = AtWork::new(&server);
        if state != "idle" {
            assert!(desk.order(Act::Start(CHOICE)).await);
            desk.watched().await;
        }
        if state == "stopping" {
            assert!(desk.order(Act::Stop).await);
        }
        desk.signals.send("SIGINT").await.unwrap();
        let slot = desk.slot.clone();
        assert_eq!(desk.close().await, Closed::Signal, "{state}");
        assert!(slot.is_free());
        assert_eq!(server.rooms(), 0, "{state}");
        server.seen.video.store(0, Ordering::Relaxed);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_closing_while_it_stops_waits_for_the_end() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.watched().await;
    desk.studio.hangs.store(true, Ordering::Relaxed);
    assert!(desk.order(Act::Stop).await);
    // Nothing else is taken meanwhile, and everything is answered
    assert!(!desk.order(Act::Start(CHOICE)).await);
    assert!(!desk.order(Act::Home).await);
    assert!(desk.order(Act::Quit { confirmed: false }).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!desk.desk.is_finished(), "the encoder still runs");
    desk.studio.hangs.store(false, Ordering::Relaxed);
    assert_eq!(desk.close().await, Closed::Panel);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_what_goes_wrong_is_told_and_leads_on() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    // Every room taken
    server
        .seen
        .rooms
        .lock()
        .unwrap()
        .extend(100..100 + MAX_ROOMS);
    assert!(desk.order(Act::Start(CHOICE)).await);
    assert_eq!(desk.ended().await.0, Kind::ServerFull);
    assert!(desk.slot.is_free(), "nothing goes on behind it");
    assert!(!desk.order(Act::Stop).await, "there is nothing to stop");
    assert!(desk.order(Act::Home).await);
    desk.idle().await;
    assert!(!desk.order(Act::Home).await);
    server.seen.rooms.lock().unwrap().clear();
    // The capture ends on its own, with a secret in what it says
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.watched().await;
    let why = format!("broke with {}", secret().expose());
    desk.end_capture(Trouble::new(Kind::Capture, why));
    let (kind, detail) = desk.ended().await;
    assert_eq!(kind, Kind::Capture);
    assert_eq!(detail, "screen capture ended: broke with (...)");
    assert_eq!(server.rooms(), 0);
    // And again from there
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.watched().await;
    assert!(desk.order(Act::Stop).await);
    desk.idle().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_server_that_does_not_answer_is_not_waited_for_without_end() {
    let slot = EncoderSlot::new();
    for until in [Until::Asked, Until::Room] {
        let server = Server::new(until);
        let mut transmission = with_frames(&slot);
        transmission.patience.room = Duration::from_millis(300);
        let (panel, secret) = (panel::creating(), secret());
        let served = transmission.serve(&server.address, Some(&secret), &panel, "the panel");
        let ended = tokio::time::timeout(Duration::from_secs(3), served).await;
        let trouble = ended.expect("in time").unwrap_err();
        assert_eq!(trouble.kind, Kind::ServerSilent, "{until:?}");
        transmission.stop().await;
    }
}

/// The sound shows only while a transmission has it.
#[cfg(feature = "audio")]
#[tokio::test(flavor = "multi_thread")]
async fn test_the_sound_is_there_if_it_was_chosen() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::with_sound(&server, sound());
    let sound_on = || desk.panel.lock().unwrap().sound_on;
    for sound in [true, false] {
        server.seen.audio.store(0, Ordering::Relaxed);
        assert!(!sound_on());
        assert!(desk.order(Act::Start(Choice { sound, ..CHOICE })).await);
        desk.watched().await;
        assert_eq!(sound_on(), sound);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(server.seen.audio.load(Ordering::Relaxed) > 0, sound);
        assert!(desk.order(Act::Stop).await);
        desk.idle().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_closing_the_dialog_goes_back_without_an_error() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    desk.studio.asks.store(true, Ordering::Relaxed);
    for _ in 0..3 {
        assert!(desk.order(Act::Start(CHOICE)).await);
        desk.choose(Err(Trouble::new(Kind::Cancelled, "portal: cancelled")))
            .await;
        desk.until("idle", |panel| {
            assert!(!matches!(panel.phase, Phase::Ended { .. }), "an error");
            matches!(panel.phase, Phase::Idle { room_left: false })
        })
        .await;
    }
    assert_eq!(server.seen.made.load(Ordering::Relaxed), 0, "no room");
    // One that does not work is an error
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.choose(Err(Trouble::new(Kind::Portal, "portal: broken")))
        .await;
    assert_eq!(
        desk.ended().await,
        (Kind::Portal, "portal: broken".to_owned())
    );
    // And the same page goes on to transmit
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.choose(Ok(())).await;
    desk.watched().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_stop_at_any_moment_of_the_start_leaves_nothing() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    desk.studio.asks.store(true, Ordering::Relaxed);
    // With the dialog open
    assert!(desk.order(Act::Start(CHOICE)).await);
    let dialogs = || desk.studio.dialogs.load(Ordering::SeqCst);
    wait_until("the dialog", LIMIT, || dialogs() == 1).await;
    assert!(desk.order(Act::Stop).await);
    desk.idle().await;
    assert_eq!(dialogs(), 0, "the dialog stays on the desktop");
    // And from there to the first image, every few milliseconds
    for wait in (0..160).step_by(8) {
        *desk.studio.choose.lock().unwrap() = None;
        assert!(desk.order(Act::Start(CHOICE)).await);
        desk.choose(Ok(())).await;
        tokio::time::sleep(Duration::from_millis(wait)).await;
        assert!(desk.order(Act::Stop).await, "{wait} ms");
        desk.idle().await;
        assert!(desk.slot.is_free(), "{wait} ms");
        assert_eq!(desk.studio.running.load(Ordering::SeqCst), 0, "{wait} ms");
        wait_until("no room", LIMIT, || server.rooms() == 0).await;
    }
    assert_eq!(desk.studio.most.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_encoder_that_does_not_end_blocks_the_next_start() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.watched().await;
    desk.studio.hangs.store(true, Ordering::Relaxed);
    let stopping = Instant::now();
    assert!(desk.order(Act::Stop).await);
    assert_eq!(desk.ended().await.0, Kind::EncoderStuck);
    let waited = stopping.elapsed().as_secs_f64();
    assert!((4.9..7.0).contains(&waited), "{waited} s");
    assert_eq!(server.rooms(), 0, "the room does not wait for it");
    // Refused, whatever the page shows
    assert!(!desk.order(Act::Start(CHOICE)).await);
    assert!(!desk.order(Act::Home).await);
    assert_eq!(desk.studio.started.load(Ordering::Relaxed), 1);
    // It ends after all: free again, without a click
    desk.studio.hangs.store(false, Ordering::Relaxed);
    desk.idle().await;
    server.seen.video.store(0, Ordering::Relaxed);
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.watched().await;
    assert_eq!(desk.studio.most.load(Ordering::SeqCst), 1, "never two");
    // Stuck again: the program can be closed all the same
    desk.studio.hangs.store(true, Ordering::Relaxed);
    assert!(desk.order(Act::Stop).await);
    assert_eq!(desk.ended().await.0, Kind::EncoderStuck);
    assert!(desk.order(Act::Quit { confirmed: false }).await);
    let (closed, transmission) = desk.desk.await.unwrap();
    assert_eq!(closed, Closed::Panel);
    // As `main` does: it gives up after a while
    let long = async {
        tokio::time::sleep(Duration::from_millis(5500)).await;
        "it takes too long".to_owned()
    };
    let exit = tokio::time::timeout(LIMIT, stop_before_exit(transmission, long)).await;
    assert!(exit.expect("it closes").is_err(), "said to be stuck");
    desk.studio.hangs.store(false, Ordering::Relaxed);
}

/// KDE's own indicator.
#[tokio::test(flavor = "multi_thread")]
async fn test_sharing_ended_by_the_system_is_told_and_can_start_again() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    for _ in 0..2 {
        server.seen.video.store(0, Ordering::Relaxed);
        assert!(desk.order(Act::Start(CHOICE)).await);
        desk.watched().await;
        desk.end_capture(Trouble::new(Kind::SharingEnded, "sharing was ended"));
        assert_eq!(desk.ended().await.0, Kind::SharingEnded);
        assert!(desk.slot.is_free());
        assert_eq!(server.rooms(), 0);
    }
}

#[test]
fn test_20_transmissions_from_the_panel_leave_nothing_behind() {
    alone("desk::cycles_from_the_panel");
}

/// Of every three, one is stopped, one ended by the system and one cancelled at the dialog, first.
/// In every other one another screen is asked for, and half of the times chosen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run by test_20_transmissions_from_the_panel_leave_nothing_behind, alone in its process"]
async fn cycles_from_the_panel() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::with_sound(&server, sound());
    desk.studio.asks.store(true, Ordering::Relaxed);
    let choice = Choice {
        sound: cfg!(feature = "audio"),
        ..CHOICE
    };
    let mut before = None;
    for cycle in 0..FIRST + cycles() {
        if cycle == FIRST {
            before = Some(Usage::settled().await);
        }
        server.seen.video.store(0, Ordering::Relaxed);
        if cycle % 3 == 2 {
            assert!(desk.order(Act::Start(choice)).await);
            desk.choose(Err(Trouble::new(Kind::Cancelled, ""))).await;
            desk.idle().await;
        }
        assert!(desk.order(Act::Start(choice)).await, "{cycle}");
        desk.choose(Ok(())).await;
        desk.watched().await;
        if cycle % 2 == 1 {
            desk.asks_for_another().await;
            let cancelled = Trouble::new(Kind::Cancelled, "");
            desk.choose(if cycle % 4 == 1 {
                Ok(())
            } else {
                Err(cancelled)
            })
            .await;
            desk.switching(Switching::No).await;
        }
        if cycle % 3 == 1 {
            desk.end_capture(Trouble::new(Kind::SharingEnded, ""));
            desk.ended().await;
            assert!(desk.order(Act::Home).await);
        } else {
            assert!(desk.order(Act::Stop).await);
        }
        desk.idle().await;
        assert_eq!(server.rooms(), 0, "{cycle}");
        desk.studio.assert_clean(&cycle.to_string());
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
    assert_eq!(desk.studio.most.load(Ordering::SeqCst), 1);
}

/// Another screen is chosen while it transmits.
impl AtWork {
    async fn asks_for_another(&self) {
        assert!(self.order(Act::Screen).await);
        let dialogs = || self.studio.dialogs.load(Ordering::SeqCst);
        wait_until("the dialog", LIMIT, || dialogs() == 1).await;
    }

    async fn switching(&self, is: Switching) {
        self.until(&format!("{is:?}"), |panel| panel.switching == is)
            .await;
    }

    /// The viewer goes on getting video.
    async fn video_goes_on(&self, server: &Server) {
        let packets = || server.seen.video.load(Ordering::Relaxed);
        let before = packets();
        wait_until("more video", LIMIT, || packets() > before + 20).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_another_screen_keeps_the_viewer_the_link_and_the_sound() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::with_sound(&server, sound());
    let choice = Choice {
        sound: cfg!(feature = "audio"),
        ..CHOICE
    };
    assert!(desk.order(Act::Start(choice)).await);
    desk.watched().await;
    let turn = desk.turn();
    let link = |panel: &Panel| match &panel.phase {
        Phase::Live { viewer_link, .. } => viewer_link.clone(),
        other => panic!("{other:?}"),
    };
    let first = link(&desk.panel.lock().unwrap());
    for screen in 2..5 {
        desk.asks_for_another().await;
        // With the one of before on the air, and once
        assert!(!desk.order(Act::Screen).await, "a double click");
        assert_eq!(desk.studio.running.load(Ordering::SeqCst), 1);
        desk.video_goes_on(&server).await;
        desk.choose(Ok(())).await;
        desk.switching(Switching::No).await;
        assert_eq!(desk.studio.started.load(Ordering::Relaxed), screen);
        desk.video_goes_on(&server).await;
        if choice.sound {
            let packets = || server.seen.audio.load(Ordering::Relaxed);
            let before = packets();
            wait_until("more sound", LIMIT, || packets() > before + 10).await;
        }
    }
    {
        let panel = desk.panel.lock().unwrap();
        assert_eq!((panel.viewers, panel.link_changes), (1, 0));
        assert_eq!((panel.turn, link(&panel)), (turn, first));
    }
    let count = |count: &AtomicUsize| count.load(Ordering::Relaxed);
    let seen = &server.seen;
    assert_eq!((count(&seen.made), count(&seen.offers)), (1, 1));
    assert_eq!(desk.studio.most.load(Ordering::SeqCst), 1, "never two");
    assert!(desk.order(Act::Stop).await);
    desk.idle().await;
    desk.studio.assert_clean("stopped");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_without_another_screen_the_one_on_the_air_stays() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.watched().await;
    for (kind, then) in [
        (Kind::Cancelled, Switching::No),
        (Kind::Portal, Switching::Failed),
        (Kind::Cancelled, Switching::No),
    ] {
        desk.asks_for_another().await;
        desk.choose(Err(Trouble::new(kind, "portal"))).await;
        desk.switching(then).await;
        desk.video_goes_on(&server).await;
        assert!(is_live(&desk.panel.lock().unwrap()));
        assert_eq!(desk.studio.started.load(Ordering::Relaxed), 1);
    }
    assert!(desk.order(Act::Stop).await);
    desk.idle().await;
    desk.studio.assert_clean("stopped");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_the_rate_goes_on_from_where_it_was() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    desk.studio.adapts.store(true, Ordering::Relaxed);
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.watched().await;
    let rates = || desk.studio.rates.lock().unwrap().clone();
    // The start's is under the ceiling
    wait_until("a rate for it", LIMIT, || {
        rates().iter().any(|(encoder, _)| *encoder == 0) && rates().len() > 1
    })
    .await;
    desk.asks_for_another().await;
    let old = |rates: &[(usize, u32)]| rates.iter().rfind(|r| r.0 == 0).unwrap().1;
    desk.choose(Ok(())).await;
    desk.switching(Switching::No).await;
    let all = rates();
    let last = old(&all);
    assert!(last < CEILING_BPS, "{all:?}");
    // What it opens with, and what it is told once it is the source's
    let new: Vec<u32> = all.iter().filter(|r| r.0 == 1).map(|r| r.1).collect();
    assert_eq!(new, [last, last], "{all:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_another_screen_that_fails_ends_it_with_the_reason() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    for (why, told) in [
        (Kind::Capture, Kind::NewScreen),
        // Of the new one, as soon as it was chosen
        (Kind::SharingEnded, Kind::SharingEnded),
    ] {
        server.seen.video.store(0, Ordering::Relaxed);
        assert!(desk.order(Act::Start(CHOICE)).await);
        desk.watched().await;
        let started = desk.studio.started.load(Ordering::Relaxed);
        desk.asks_for_another().await;
        desk.studio.blank.store(true, Ordering::Relaxed);
        desk.choose(Ok(())).await;
        wait_until("the new one", LIMIT, || {
            desk.studio.started.load(Ordering::Relaxed) > started
        })
        .await;
        desk.end_capture(Trouble::new(why, "broken"));
        let (kind, _) = desk.ended().await;
        assert_eq!(kind, told);
        desk.studio.assert_clean("failed");
        assert_eq!(server.rooms(), 0);
    }
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.watched().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_old_encoder_that_does_not_end_never_meets_the_new() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.watched().await;
    desk.asks_for_another().await;
    desk.studio.hangs.store(true, Ordering::Relaxed);
    let choosing = Instant::now();
    desk.choose(Ok(())).await;
    assert_eq!(desk.ended().await.0, Kind::EncoderStuck);
    let waited = choosing.elapsed().as_secs_f64();
    assert!((4.9..7.0).contains(&waited), "{waited} s");
    assert_eq!(desk.studio.started.load(Ordering::Relaxed), 1);
    assert_eq!(desk.studio.sessions.load(Ordering::SeqCst), 0, "given back");
    assert!(!desk.order(Act::Start(CHOICE)).await, "blocked");
    assert_eq!(server.rooms(), 0);
    desk.studio.hangs.store(false, Ordering::Relaxed);
    desk.idle().await;
    desk.studio.assert_clean("ended at last");
}

/// Stop, close and KDE's indicator, at every point of a change.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_end_in_the_middle_of_a_change_leaves_nothing() {
    let server = Server::new(Until::Watched);
    let desk = AtWork::new(&server);
    let start = async || {
        server.seen.video.store(0, Ordering::Relaxed);
        assert!(desk.order(Act::Start(CHOICE)).await);
        desk.watched().await;
        desk.asks_for_another().await;
    };
    // With the dialog open
    start().await;
    assert!(desk.order(Act::Stop).await);
    desk.idle().await;
    desk.studio.assert_clean("stopped with the dialog open");
    start().await;
    desk.end_capture(Trouble::new(Kind::SharingEnded, "KDE"));
    assert_eq!(desk.ended().await.0, Kind::SharingEnded);
    desk.studio
        .assert_clean("ended by KDE with the dialog open");
    // From the choice on. The new one never has a picture, so that the stop finds it on its way
    for wait in (0..40).step_by(4) {
        start().await;
        desk.studio.blank.store(true, Ordering::Relaxed);
        desk.choose(Ok(())).await;
        tokio::time::sleep(Duration::from_millis(wait)).await;
        assert!(desk.order(Act::Stop).await, "{wait} ms");
        desk.idle().await;
        desk.studio.blank.store(false, Ordering::Relaxed);
        desk.studio.assert_clean(&format!("{wait} ms"));
        assert!(desk.slot.is_free(), "{wait} ms");
        assert_eq!(server.rooms(), 0, "{wait} ms");
    }
    // And the program's end
    start().await;
    desk.studio.blank.store(true, Ordering::Relaxed);
    desk.choose(Ok(())).await;
    desk.switching(Switching::Changing).await;
    assert!(desk.order(Act::Quit { confirmed: true }).await);
    let studio = Arc::clone(&desk.studio);
    assert_eq!(desk.close().await, Closed::Panel);
    studio.assert_clean("closed");
    assert_eq!(server.rooms(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_wrong_settings_are_told_until_they_are_right() {
    let server = Server::new(Until::Watched);
    let folder = Folder::new();
    let access = Access::Settings(Settings::at(&folder.0), Known::default());
    let desk = AtWork::opened(access, None, None);
    assert_eq!(desk.ended().await.0, Kind::SettingsMissing);
    // Neither a start nor another look goes past them
    assert!(desk.order(Act::Start(CHOICE)).await);
    assert!(desk.order(Act::Home).await);
    assert_eq!(desk.ended().await.0, Kind::SettingsMissing);
    assert_eq!(desk.studio.started.load(Ordering::Relaxed), 0);
    folder.right(&server.address.authority);
    assert!(desk.order(Act::Home).await);
    desk.idle().await;
    assert!(desk.order(Act::Start(CHOICE)).await);
    desk.watched().await;
    assert!(desk.order(Act::Stop).await);
    desk.idle().await;
    // Wrong again since
    std::fs::remove_file(folder.0.join("the secret")).unwrap();
    assert!(desk.order(Act::Start(CHOICE)).await);
    assert_eq!(desk.ended().await.0, Kind::SecretWrong);
    assert_eq!(desk.studio.started.load(Ordering::Relaxed), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_it_closes_by_itself_only_when_it_is_of_no_use() {
    let server = Server::new(Until::Watched);
    let (pages, limit) = (Pages::new(), Duration::from_secs(1));
    let kept = Arc::new(Mutex::new(Vec::new()));
    let keeping = Arc::clone(&kept);
    let alone = Alone {
        pages: pages.clone(),
        limit,
        keep: Box::new(move |choice| keeping.lock().unwrap().push(choice)),
    };
    let access = Access::Given(server.address.clone(), Some(secret()));
    let desk = AtWork::opened(access, Some(alone), None);
    let longer = || tokio::time::sleep(limit * 5 / 2);
    // A page in the background, which asks for nothing
    let page = pages.open();
    longer().await;
    assert!(!desk.desk.is_finished(), "with a page");
    // It transmits, with nobody looking at the panel
    assert!(desk.order(Act::Start(CHOICE)).await);
    drop(page);
    desk.watched().await;
    longer().await;
    assert!(is_live(&desk.panel.lock().unwrap()));
    assert!(desk.order(Act::Stop).await);
    desk.idle().await;
    let stopped = Instant::now();
    assert_eq!(desk.close().await, Closed::Itself);
    assert!(
        stopped.elapsed() >= limit * 9 / 10,
        "{:?}",
        stopped.elapsed()
    );
    assert_eq!(*kept.lock().unwrap(), [CHOICE]);
}

/// An encoder that hangs keeps the program there: the lock against a second one goes with it.
#[tokio::test(flavor = "multi_thread")]
async fn test_it_does_not_close_by_itself_with_an_encoder_that_hangs() {
    let server = Server::new(Until::Watched);
    let alone = Alone {
        pages: Pages::new(),
        limit: Duration::from_millis(500),
        keep: Box::new(|_| ()),
    };
    let access = Access::Given(server.address.clone(), Some(secret()));
    // Within its first second: from then on it would close
    let desk = AtWork::opened(access, Some(alone), None);
    if !desk.order(Act::Start(CHOICE)).await {
        panic!("closed already");
    }
    desk.watched().await;
    desk.studio.hangs.store(true, Ordering::Relaxed);
    assert!(desk.order(Act::Stop).await);
    assert_eq!(desk.ended().await.0, Kind::EncoderStuck);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!desk.desk.is_finished());
    desk.studio.hangs.store(false, Ordering::Relaxed);
    assert_eq!(desk.close().await, Closed::Itself);
}
