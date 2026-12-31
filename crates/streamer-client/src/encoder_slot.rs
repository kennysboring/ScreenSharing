//! One encoder at a time. The GPU's encoder has hung this PC before (see
//! `vaapi_encoder::kernel`), so a transmission only opens one once the thread of the last has
//! ended, and not at all while it does not end.
//!
//! The [`EncoderPermit`] says whose turn it is. It stays with a thread that does nothing but wait
//! for the encoder's to end, so it comes back exactly then: whoever stopped waiting, and however
//! the encoder's thread ended.

use crate::trouble::{Kind, Trouble};
use std::{sync::Arc, thread, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

/// How long an encoder's thread may take to end.
pub const STOP_LIMIT: Duration = Duration::from_secs(5);
/// And what comes after it: closing the portal's session, which has limits of its own.
const AFTER_LIMIT: Duration = Duration::from_secs(3);

const BUSY: &str = "the encoder of the last transmission did not stop: no other starts beside it. \
                    Close the program and open it again; if that does not help, restart the PC";

/// Why no transmission starts while an encoder does not end.
pub fn stuck() -> Trouble {
    Trouble::new(Kind::EncoderStuck, BUSY)
}

#[derive(Clone)]
pub struct EncoderSlot(Arc<Semaphore>);

/// The right to run an encoder.
pub struct EncoderPermit(#[allow(dead_code)] OwnedSemaphorePermit);

impl EncoderSlot {
    pub fn new() -> Self {
        Self(Arc::new(Semaphore::new(1)))
    }

    /// The permit, or an error if the last encoder still runs after [`STOP_LIMIT`].
    #[cfg_attr(not(feature = "vaapi"), allow(dead_code))]
    pub async fn take(&self) -> Result<EncoderPermit, Trouble> {
        match tokio::time::timeout(STOP_LIMIT, Arc::clone(&self.0).acquire_owned()).await {
            Ok(Ok(permit)) => Ok(EncoderPermit(permit)),
            _ => Err(stuck()),
        }
    }

    pub fn is_free(&self) -> bool {
        self.0.available_permits() > 0
    }

    /// Resolves once no encoder runs.
    pub async fn free(&self) {
        let _ = self.0.acquire().await;
    }
}

/// Waits for an encoder's thread, holding the permit. Started before that thread: if it cannot be,
/// no encoder is open yet.
#[cfg_attr(not(feature = "vaapi"), allow(dead_code))]
pub struct Joiner<T>(std::sync::mpsc::Sender<Joining<T>>);

type Joining<T> = (thread::JoinHandle<T>, oneshot::Sender<thread::Result<T>>);

#[cfg_attr(not(feature = "vaapi"), allow(dead_code))]
impl<T: Send + 'static> Joiner<T> {
    pub fn start(permit: EncoderPermit) -> Result<Self, String> {
        let (handles, handle) = std::sync::mpsc::channel::<Joining<T>>();
        // Not tokio's blocking threads: the program could not exit while one waits
        thread::Builder::new()
            .name("encoder-join".to_owned())
            .spawn(move || {
                // Fails if no encoder was started after all
                if let Ok((encoder, ended)) = handle.recv() {
                    let result = encoder.join();
                    drop(permit);
                    let _ = ended.send(result);
                }
            })
            .map_err(|e| format!("starting the thread that waits for the encoder: {e}"))?;
        Ok(Self(handles))
    }

    /// How the encoder's thread ends (its panic, too). The permit is back by then.
    pub fn watch(self, encoder: thread::JoinHandle<T>) -> oneshot::Receiver<thread::Result<T>> {
        let (ended, end) = oneshot::channel();
        // The thread waits for this and for nothing else
        let _ = self.0.send((encoder, ended));
        end
    }
}

/// A running encoder: stops it, or tells when it ended on its own.
pub struct EncoderThread {
    ask_to_stop: Box<dyn Fn() + Send + Sync>,
    ended: oneshot::Receiver<Result<(), Trouble>>,
    /// Kept once known, so asking again never polls the finished channel
    outcome: Option<Result<(), Trouble>>,
    slot: EncoderSlot,
    /// Its end on its own is the transmission's (the screen's: the user stopped sharing)
    pub ends_all: bool,
}

#[cfg_attr(not(feature = "vaapi"), allow(dead_code))]
impl EncoderThread {
    /// `ended` resolves when all is over: `Ok` only if it was asked to stop.
    pub fn new(
        ask_to_stop: impl Fn() + Send + Sync + 'static,
        ended: oneshot::Receiver<Result<(), Trouble>>,
        slot: EncoderSlot,
    ) -> Self {
        Self {
            ask_to_stop: Box::new(ask_to_stop),
            ended,
            outcome: None,
            slot,
            ends_all: true,
        }
    }

    /// Cancel-safe (for `select!`), and repeats the outcome once known.
    pub async fn ended(&mut self) -> Result<(), Trouble> {
        if let Some(outcome) = &self.outcome {
            return outcome.clone();
        }
        let outcome = (&mut self.ended)
            .await
            .unwrap_or_else(|_| Err("the screen capture task ended".into()));
        self.outcome = Some(outcome.clone());
        outcome
    }

    /// Stops it and waits for its end: [`STOP_LIMIT`] at most for the encoder, then
    /// [`AFTER_LIMIT`] for the rest. One that had already ended on
    /// its own is no error: that was told when it happened.
    pub async fn stop(&mut self) -> Result<(), String> {
        if self.outcome.is_some() {
            return Ok(());
        }
        (self.ask_to_stop)();
        let slot = self.slot.clone();
        if tokio::time::timeout(STOP_LIMIT, slot.free()).await.is_err() {
            return Err(format!(
                "the encoder did not stop within {} s",
                STOP_LIMIT.as_secs()
            ));
        }
        // How it ended does not matter: it is over
        match tokio::time::timeout(AFTER_LIMIT, self.ended()).await {
            Ok(_) => Ok(()),
            Err(_) => Err("the screen's session did not close in time".to_owned()),
        }
    }
}

/// Whoever drops it without waiting does not leave it running.
impl Drop for EncoderThread {
    fn drop(&mut self) {
        if self.outcome.is_none() {
            (self.ask_to_stop)();
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A thread in an encoder's place: it runs until it is told to end, or `hangs` until what is
    /// returned is dropped.
    pub async fn fake_encoder(
        slot: &EncoderSlot,
        hangs: bool,
    ) -> Result<(EncoderThread, mpsc::Sender<()>), Trouble> {
        let joiner = Joiner::start(slot.take().await?)?;
        let (stop, stopped) = mpsc::channel::<()>();
        let (release, released) = mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            let _ = stopped.recv();
            if hangs {
                let _ = released.recv();
            }
        });
        let joined = joiner.watch(thread);
        let (ended_tx, ended) = oneshot::channel();
        tokio::spawn(async move {
            let _ = ended_tx.send(joined.await.map(|_| ()).map_err(|e| e.to_string().into()));
        });
        let ask = move || {
            let _ = stop.send(());
        };
        Ok((EncoderThread::new(ask, ended, slot.clone()), release))
    }

    async fn soon_free(slot: &EncoderSlot) {
        let free = tokio::time::timeout(Duration::from_secs(2), slot.free());
        free.await.expect("the permit came back");
    }

    #[tokio::test]
    async fn test_the_next_encoder_waits_for_the_end_of_the_last() {
        let slot = EncoderSlot::new();
        let (mut first, release) = fake_encoder(&slot, true).await.expect("free");
        let next = tokio::spawn({
            let slot = slot.clone();
            async move { slot.take().await.map(|_| ()) }
        });
        let stopping = tokio::spawn(async move { first.stop().await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!next.is_finished(), "asked to stop is not ended");
        drop(release);
        assert_eq!(stopping.await.unwrap(), Ok(()));
        assert_eq!(next.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn test_an_encoder_that_does_not_end_blocks_the_next_until_it_does() {
        let slot = EncoderSlot::new();
        let (mut stuck, release) = fake_encoder(&slot, true).await.expect("free");
        let start = std::time::Instant::now();
        let problem = stuck.stop().await.unwrap_err();
        assert!(problem.contains("did not stop within 5 s"), "{problem}");
        // Nobody holds it any more, and that changes nothing
        drop(stuck);
        for _ in 0..2 {
            // The limit without waiting for it
            tokio::time::pause();
            let refused = fake_encoder(&slot, false).await.map(|_| ()).unwrap_err();
            tokio::time::resume();
            assert_eq!(refused.kind, Kind::EncoderStuck);
        }
        let took = start.elapsed();
        assert!((4..8).contains(&took.as_secs()), "{took:?}");
        drop(release);
        soon_free(&slot).await;
        assert!(fake_encoder(&slot, false).await.is_ok());
    }

    #[tokio::test]
    async fn test_the_permit_comes_back_however_the_encoder_ends() {
        let slot = EncoderSlot::new();
        // It panicked
        let joiner = Joiner::start(slot.take().await.unwrap()).unwrap();
        let end = joiner.watch(thread::spawn(|| panic!("expected in this test")));
        assert!(end.await.expect("told").is_err());
        soon_free(&slot).await;
        // It never started
        drop(Joiner::<()>::start(slot.take().await.unwrap()).unwrap());
        soon_free(&slot).await;
        // Nobody waited for it
        drop(fake_encoder(&slot, false).await.unwrap());
        soon_free(&slot).await;
    }

    #[test]
    fn test_the_program_can_exit_beside_an_encoder_that_hangs() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let slot = EncoderSlot::new();
        let (stuck, release) = runtime.block_on(fake_encoder(&slot, true)).unwrap();
        let start = std::time::Instant::now();
        drop(stuck);
        drop(runtime);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(!slot.is_free());
        drop(release);
    }
}
