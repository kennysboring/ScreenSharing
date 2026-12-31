//! `--panel`: transmissions started and stopped from the local panel, one at a time.
//!
//! The panel's pages do nothing themselves: they send orders here, and [`Desk::run`] takes them one
//! after the other. Each order says the turn its page was showing, and the turn changes with every
//! start and every end: the second click of a double one, or a page that is behind another, asks
//! for something that is over, and is refused.
//!
//! No transmission starts while the encoder of the last one runs: if it does not end within the
//! limit of its stop, the panel says so and refuses, until it does.

use crate::{
    Options, SourceKind, StartAudio,
    encoder_slot::{EncoderSlot, stuck},
    mode::Mode,
    panel::{Panel, Phase, SharedPanel, Step, Switching},
    signaling::ServerAddr,
    transmission::{ROOM_NOT_CLOSED, Transmission},
    trouble::{Kind, Trouble},
};
use common::secret::Secret;
use std::{convert::Infallible, sync::MutexGuard};
use tokio::sync::{mpsc, oneshot};

/// Orders that may wait: more than anyone clicks.
const QUEUE: usize = 16;

/// What is chosen before a transmission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub mode: Mode,
    pub sound: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Start(Choice),
    /// Of a start, too
    Stop,
    /// Asks for another screen, with this one on the air
    Screen,
    /// From an error back to the beginning
    Home,
    /// Closes the program. While it transmits, only if the person was asked and `confirmed`
    Quit {
        confirmed: bool,
    },
}

struct Order {
    turn: u64,
    act: Act,
    /// Whether it was done, or begun; the panel shows it by then
    answer: oneshot::Sender<bool>,
}

/// The panel's way to the desk.
#[derive(Clone)]
pub struct Remote(mpsc::Sender<Order>);

impl Remote {
    /// False if it does not apply (any more). `None`: the desk is gone, or has too much to do.
    pub async fn order(&self, turn: u64, act: Act) -> Option<bool> {
        let (answer, answered) = oneshot::channel();
        let order = Order { turn, act, answer };
        self.0.try_send(order).ok()?;
        answered.await.ok()
    }
}

/// Who closed the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closed {
    /// A signal
    Signal,
    Panel,
}

/// How a transmission ended.
enum End {
    Stopped,
    /// On its own
    Itself(Trouble),
    Closed(Closed),
}

pub struct Desk {
    /// The command line's, for what the panel does not ask
    pub options: Options,
    /// `None`: this build has no sound
    pub start_audio: Option<StartAudio>,
    pub server: ServerAddr,
    pub room_secret: Secret,
    pub panel: SharedPanel,
    pub panel_url: String,
    pub slot: EncoderSlot,
    /// Makes each transmission
    pub make: Box<dyn Fn(EncoderSlot) -> Transmission + Send + Sync>,
    orders: mpsc::Receiver<Order>,
    /// The one going on. Here, and not in [`Self::run`]'s future: whoever drops that finds it, and
    /// gives back what it holds
    transmission: Option<Transmission>,
}

impl Desk {
    pub fn new(
        options: Options,
        start_audio: Option<StartAudio>,
        server: ServerAddr,
        room_secret: Secret,
        panel: SharedPanel,
        panel_url: String,
    ) -> (Self, Remote) {
        let (remote, orders) = mpsc::channel(QUEUE);
        let desk = Self {
            options,
            start_audio,
            server,
            room_secret,
            panel,
            panel_url,
            slot: EncoderSlot::new(),
            make: Box::new(Transmission::for_panel),
            orders,
            transmission: None,
        };
        (desk, Remote(remote))
    }

    /// What is left to give back, after [`Self::run`].
    pub fn into_transmission(self) -> Transmission {
        self.transmission
            .unwrap_or_else(|| Transmission::new(self.slot))
    }

    /// Takes orders until the program is to close. A transmission may be going on then.
    pub async fn run(&mut self, signals: &mut mpsc::Receiver<&'static str>) -> Closed {
        loop {
            let stuck = !self.slot.is_free();
            let order = tokio::select! {
                () = self.slot.free(), if stuck => {
                    println!("the encoder of the last transmission stopped at last");
                    self.show(Phase::Idle { room_left: false });
                    continue;
                }
                Some(name) = signals.recv() => {
                    println!("stopping ({name})");
                    self.show(Phase::Closing);
                    return Closed::Signal;
                }
                Some(order) = self.orders.recv() => order,
            };
            let Order { turn, act, answer } = order;
            match act {
                Act::Start(choice) if self.may_start(turn) => {
                    self.begin(choice);
                    let _ = answer.send(true);
                    if let Some(closed) = self.transmit(choice, signals).await {
                        return closed;
                    }
                }
                Act::Home if !stuck && matches!(self.now().phase, Phase::Ended { .. }) => {
                    self.show(Phase::Idle { room_left: false });
                    let _ = answer.send(true);
                }
                Act::Quit { .. } => {
                    self.show(Phase::Closing);
                    let _ = answer.send(true);
                    println!("closing (asked on the panel)");
                    return Closed::Panel;
                }
                _ => {
                    let _ = answer.send(false);
                }
            }
        }
    }

    fn now(&self) -> MutexGuard<'_, Panel> {
        self.panel.lock().unwrap()
    }

    fn show(&self, phase: Phase) {
        self.now().phase = phase;
    }

    fn may_start(&self, turn: u64) -> bool {
        self.now().turn == turn && self.slot.is_free()
    }

    fn begin(&self, choice: Choice) {
        let mut panel = self.now();
        panel.turn += 1;
        panel.begin(match self.options.source {
            SourceKind::Screen => Step::Screen,
            _ => Step::Image,
        });
        if let Some(desk) = &mut panel.desk {
            desk.choice = choice;
        }
    }

    /// One transmission, from its start to the end of all it held. Says who closed the program, if
    /// that is how it ended.
    async fn transmit(
        &mut self,
        choice: Choice,
        signals: &mut mpsc::Receiver<&'static str>,
    ) -> Option<Closed> {
        println!(
            "starting (asked on the panel): {}{}",
            choice.mode.describe(),
            if choice.sound { ", with sound" } else { "" }
        );
        let transmission = self.transmission.insert((self.make)(self.slot.clone()));
        let (screens, orders) = mpsc::channel(1);
        transmission.take_orders(orders);
        let options = Options {
            mode: Some(choice.mode),
            audio: choice.sound,
            ..self.options.clone()
        };
        let start_audio = self.start_audio.clone().filter(|_| choice.sound);
        let end = {
            let panel = &self.panel;
            let work = async {
                transmission.start(&options, start_audio, panel).await?;
                panel.lock().unwrap().sound_on = choice.sound;
                let served =
                    transmission.serve(&self.server, &self.room_secret, panel, &self.panel_url);
                served.await
            };
            tokio::pin!(work);
            loop {
                tokio::select! {
                    Some(name) = signals.recv() => {
                        println!("stopping ({name})");
                        panel.lock().unwrap().phase = Phase::Closing;
                        break End::Closed(Closed::Signal);
                    }
                    Some(Order { turn, act, answer }) = self.orders.recv() => {
                        let mut now = panel.lock().unwrap();
                        let same = now.turn == turn;
                        let live = matches!(now.phase, Phase::Live { .. });
                        match act {
                            Act::Stop if same => {
                                now.phase = Phase::Stopping;
                                let _ = answer.send(true);
                                println!("stopping (asked on the panel)");
                                break End::Stopped;
                            }
                            Act::Screen if same && live && now.may_switch() => {
                                let asked = screens.try_send(()).is_ok();
                                if asked {
                                    now.switching = Switching::Choosing;
                                    println!("another screen (asked on the panel)");
                                }
                                let _ = answer.send(asked);
                            }
                            Act::Quit { confirmed } if !live || confirmed && same => {
                                now.phase = Phase::Closing;
                                let _ = answer.send(true);
                                println!("closing (asked on the panel)");
                                break End::Closed(Closed::Panel);
                            }
                            _ => {
                                let _ = answer.send(false);
                            }
                        }
                    }
                    ended = &mut work => break End::Itself(why(ended)),
                }
            }
        };
        match &end {
            // With the transmission as it is: the end of the program stops it, in order
            End::Closed(closed) => return Some(*closed),
            End::Itself(trouble) => {
                eprintln!("{trouble}");
                self.show(Phase::Stopping);
            }
            End::Stopped => {}
        }
        let (problems, closed) = self.wait_for_the_end(signals).await;
        for problem in &problems {
            eprintln!("{problem}");
        }
        if closed.is_some() {
            return closed;
        }
        self.transmission = None;
        let ended = match end {
            // Above all: it is what keeps the next from starting
            _ if !self.slot.is_free() => Some(stuck()),
            End::Itself(trouble) if trouble.kind != Kind::Cancelled => Some(trouble),
            _ => None,
        };
        let phase = match ended {
            Some(trouble) => Phase::Ended {
                kind: trouble.kind,
                detail: trouble.for_panel(&self.room_secret),
            },
            None => Phase::Idle {
                room_left: problems.iter().any(|p| p == ROOM_NOT_CLOSED),
            },
        };
        let mut panel = self.now();
        panel.turn += 1;
        panel.sound_on = false;
        panel.phase = phase;
        None
    }

    /// Stops the transmission. The orders that come meanwhile are answered: only closing the
    /// program is taken, for when all has stopped. A second signal does not wait for that.
    async fn wait_for_the_end(
        &mut self,
        signals: &mut mpsc::Receiver<&'static str>,
    ) -> (Vec<String>, Option<Closed>) {
        let mut closed = None;
        let Some(transmission) = &mut self.transmission else {
            return (Vec::new(), None);
        };
        let stopping = transmission.stop();
        tokio::pin!(stopping);
        loop {
            tokio::select! {
                problems = &mut stopping => return (problems, closed),
                Some(name) = signals.recv() => {
                    self.panel.lock().unwrap().phase = Phase::Closing;
                    if closed.replace(Closed::Signal) == Some(Closed::Signal) {
                        return (Vec::new(), closed);
                    }
                    println!("stopping ({name})");
                }
                Some(Order { act, answer, .. }) = self.orders.recv() => {
                    let quits = matches!(act, Act::Quit { .. });
                    if quits {
                        self.panel.lock().unwrap().phase = Phase::Closing;
                        closed.get_or_insert(Closed::Panel);
                    }
                    let _ = answer.send(quits);
                }
            }
        }
    }
}

fn why(ended: Result<Infallible, Trouble>) -> Trouble {
    match ended {
        Err(trouble) => trouble,
    }
}
