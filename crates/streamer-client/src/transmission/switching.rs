//! Another screen while the transmission goes on: who watches, the link and the sound do not
//! notice. The system's dialog opens with the current screen on the air; once a screen is chosen,
//! the encoder of the old one ends, and only then the new one's opens, behind the same
//! [`FrameSource`]. So there are never two, and the sessions only see the picture change its size.

use super::*;
use crate::{
    encoder_slot::{EncoderPermit, stuck},
    pressure::QueuePressure,
};
use std::sync::atomic::AtomicU64;

/// How long the capture may take to have a picture, after the screen was chosen.
const PICTURE_LIMIT: Duration = Duration::from_secs(15);

/// Where an encoder publishes: the same for all those of a transmission, one after the other.
#[derive(Clone)]
#[cfg_attr(not(feature = "screen"), allow(dead_code))]
pub struct Outlet {
    pub frames: broadcast::Sender<EncodedFrame>,
    /// The sessions' queues, for the encoder to skip frames when they are full
    pub pressure: Arc<QueuePressure>,
    pub skipped: Arc<AtomicU64>,
    /// The rate the last encoder had, for the next to go on from
    pub rate_bps: Option<u32>,
}

/// The system's dialog, or what a test has in its place.
pub trait Dialog: Send {
    /// What the person chose. Cancel-safe.
    fn chosen(&mut self) -> BoxFuture<'_, Result<Box<dyn Chosen>, Trouble>>;
    /// Closes it, or gives back what was chosen.
    fn give_up(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// A screen that may be captured, and is not yet.
pub trait Chosen: Send {
    fn open(
        self: Box<Self>,
        permit: EncoderPermit,
        slot: &EncoderSlot,
        outlet: Outlet,
    ) -> Result<Opened, Trouble>;
    fn give_back(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// A capture that has begun, with its encoder.
pub struct Opened {
    pub encoder: EncoderThread,
    /// What it gives, once the size of its picture is known; `None` if it ended before
    pub ready: BoxFuture<'static, Option<FrameSource>>,
}

/// Opens the dialog for another screen.
pub type AskScreen = Arc<dyn Fn(&Options) -> Result<Box<dyn Dialog>, Trouble> + Send + Sync>;

/// Waits for what `encoder` gives. After an error it may still run.
pub async fn picture(
    encoder: &mut EncoderThread,
    ready: BoxFuture<'static, Option<FrameSource>>,
) -> Result<FrameSource, Trouble> {
    match tokio::time::timeout(PICTURE_LIMIT, ready).await {
        Ok(Some(source)) => Ok(source),
        // Its outcome says why
        Ok(None) => {
            let why = encoder.ended().await.err();
            let why = why.unwrap_or_else(|| Trouble::new(Kind::Capture, "it stopped"));
            Err(Trouble::new(why.kind, format!("screen capture: {why}")))
        }
        Err(_) => Err(Trouble::new(
            Kind::Capture,
            format!(
                "screen capture: no video format negotiated within {} s",
                PICTURE_LIMIT.as_secs()
            ),
        )),
    }
}

/// From one screen to the other, in a task of its own: it gives back what it holds however it
/// goes, told to stop or not waited for.
pub struct Swap {
    /// Dropped, it tells the task to stop
    cancel: Option<oneshot::Sender<()>>,
    task: JoinHandle<Swapped>,
}

pub struct Swapped {
    /// The new one, if it runs
    pub encoder: Option<EncoderThread>,
    pub source: Result<FrameSource, Trouble>,
}

impl Swapped {
    fn failed(why: Trouble) -> Self {
        Self {
            encoder: None,
            source: Err(why),
        }
    }
}

impl Swap {
    pub fn start(
        old: Option<EncoderThread>,
        new: Box<dyn Chosen>,
        slot: EncoderSlot,
        outlet: Outlet,
    ) -> Self {
        let (cancel, cancelled) = oneshot::channel();
        let task = tokio::spawn(swap(old, new, slot, outlet, cancelled));
        Self {
            cancel: Some(cancel),
            task,
        }
    }

    /// How it went. Cancel-safe.
    pub async fn done(&mut self) -> Swapped {
        let broke = |_| Swapped::failed("changing the screen broke".into());
        (&mut self.task).await.unwrap_or_else(broke)
    }

    /// Gives it up. Within the limits of the encoders' own stops.
    pub async fn stop(mut self) -> Result<(), String> {
        self.cancel = None;
        match self.done().await.encoder {
            Some(mut encoder) => encoder.stop().await,
            None => Ok(()),
        }
    }
}

async fn swap(
    old: Option<EncoderThread>,
    new: Box<dyn Chosen>,
    slot: EncoderSlot,
    outlet: Outlet,
    mut cancelled: oneshot::Receiver<()>,
) -> Swapped {
    if let Some(mut old) = old
        && let Err(problem) = old.stop().await
    {
        eprintln!("{problem}");
    }
    let permit = if !slot.is_free() {
        Err(stuck())
    } else if cancelled.try_recv() != Err(oneshot::error::TryRecvError::Empty) {
        Err("given up".into())
    } else {
        slot.take().await
    };
    let permit = match permit {
        Ok(permit) => permit,
        Err(why) => {
            new.give_back().await;
            return Swapped::failed(why);
        }
    };
    let Opened { mut encoder, ready } = match new.open(permit, &slot, outlet) {
        Ok(opened) => opened,
        Err(why) => return Swapped::failed(why),
    };
    let source = tokio::select! {
        source = picture(&mut encoder, ready) => source,
        _ = cancelled => Err("given up".into()),
    };
    if source.is_err()
        && let Err(problem) = encoder.stop().await
    {
        eprintln!("{problem}");
    }
    Swapped {
        encoder: source.is_ok().then_some(encoder),
        source,
    }
}

/// The next order for another screen; never, in a transmission that takes none.
pub async fn asked(orders: &mut Option<mpsc::Receiver<()>>) {
    if let Some(orders) = orders
        && orders.recv().await.is_some()
    {
        return;
    }
    std::future::pending().await
}

pub async fn answer(dialog: &mut Option<Box<dyn Dialog>>) -> Result<Box<dyn Chosen>, Trouble> {
    match dialog {
        Some(dialog) => dialog.chosen().await,
        None => std::future::pending().await,
    }
}

pub async fn swapped(swap: &mut Option<Swap>) -> Swapped {
    match swap {
        Some(swap) => swap.done().await,
        None => std::future::pending().await,
    }
}
