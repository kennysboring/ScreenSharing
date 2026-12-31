//! Transmissions commanded from the panel, with a portal, an encoder and a server made up here.

use super::*;
use crate::{
    desk::{Act, Choice, Closed, Desk, Remote},
    encoder_slot::EncoderThread,
    mode::Mode,
    panel::Panel,
};
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc::Sender;

/// What stands for the screen in the transmissions of a test.
#[derive(Default)]
struct Studio {
    /// Sources started, in all
    started: AtomicUsize,
    /// Encoders running now, and the most there were at once
    running: AtomicUsize,
    most: AtomicUsize,
    /// The next encoder does not end when it is told to, until this is false again
    hangs: Arc<AtomicBool>,
    /// Ends the capture that runs, as if by itself
    end: Mutex<Option<tokio::sync::oneshot::Sender<Trouble>>>,
    /// The screen is asked for, as the portal does: the answer comes through `choose`
    asks: AtomicBool,
    choose: Mutex<Option<tokio::sync::oneshot::Sender<Result<(), Trouble>>>>,
    /// Dialogs on the desktop now
    dialogs: Arc<AtomicUsize>,
}

/// A dialog on the desktop: gone when its opening is given up.
struct Dialog(Arc<AtomicUsize>);

impl Drop for Dialog {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Studio {
    async fn start(
        self: Arc<Self>,
        frames: broadcast::Sender<EncodedFrame>,
        slot: &EncoderSlot,
        held: &mut Held,
        panel: &SharedPanel,
    ) -> Result<FrameSource, Trouble> {
        self.started.fetch_add(1, Ordering::Relaxed);
        if self.asks.load(Ordering::Relaxed) {
            panel.lock().unwrap().phase = Phase::Starting(Step::Screen);
            self.dialogs.fetch_add(1, Ordering::SeqCst);
            let _dialog = Dialog(Arc::clone(&self.dialogs));
            let (choose, chosen) = tokio::sync::oneshot::channel();
            *self.choose.lock().unwrap() = Some(choose);
            chosen.await.expect("an answer")?;
            panel.lock().unwrap().phase = Phase::Starting(Step::Image);
        }
        let permit = slot.take().await?;
        let source = FrameSource::new(frames, None, TEST_VIDEO_H264_LEVEL);
        held.encoder = Some(self.encoder(permit, slot, source.clone()));
        Ok(source)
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
            let start = Instant::now();
            while !told.load(Ordering::Relaxed) || studio.hangs.load(Ordering::Relaxed) {
                for nal in [0x67, 0x68, 0x65] {
                    source.send_for_test(nal, start.elapsed());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            studio.running.fetch_sub(1, Ordering::SeqCst);
        });
        let joined = joiner.watch(thread);
        let (end, ends) = tokio::sync::oneshot::channel::<Trouble>();
        *self.end.lock().unwrap() = Some(end);
        let (ended_tx, ended) = tokio::sync::oneshot::channel();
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
        let panel = panel::at_desk(start_audio.is_some(), true);
        let studio = Arc::<Studio>::default();
        let (mut desk, remote) = Desk::new(
            options(&["--panel", "--source", "file"]),
            start_audio,
            server.address.clone(),
            secret(),
            Arc::clone(&panel),
            "the panel".to_owned(),
        );
        let making = Arc::clone(&studio);
        desk.make = Box::new(move |slot| {
            let studio = Arc::clone(&making);
            Transmission {
                stun: None,
                start_source: Arc::new(move |_, frames, slot, held, panel| {
                    Box::pin(Arc::clone(&studio).start(frames, slot, held, panel))
                }),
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
        let served = transmission.serve(&server.address, &secret, &panel, "the panel");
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
        if cycle % 3 == 1 {
            desk.end_capture(Trouble::new(Kind::SharingEnded, ""));
            desk.ended().await;
            assert!(desk.order(Act::Home).await);
        } else {
            assert!(desk.order(Act::Stop).await);
        }
        desk.idle().await;
        assert_eq!(server.rooms(), 0, "{cycle}");
        assert_eq!(desk.studio.dialogs.load(Ordering::SeqCst), 0, "{cycle}");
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
