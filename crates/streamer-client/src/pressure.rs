//! How long the oldest NAL has been waiting in the sessions' send queues, for the encoder's
//! backpressure (`vaapi_encoder::pacer::FramePacer::poll_under`): each session writes its own
//! slot, the capture thread reads the longest wait. Atomics only, no lock on either side.
//!
//! A session's "queue" is the frames the source published that it has not finished sending:
//! the one its pacer is spreading out, and those behind it in the broadcast channel. Its slot
//! holds when the oldest of them was published (the frame it is on), or that it has none.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Sessions with a slot; one beyond these is not counted (and says so once).
pub const SLOTS: usize = 32;

/// A slot nobody holds.
const FREE: u64 = 0;
/// A session's slot with nothing waiting.
const EMPTY: u64 = 1;
/// Otherwise: microseconds from `epoch` to the oldest frame's publication, plus this.
const OFFSET: u64 = 2;

pub struct QueuePressure {
    epoch: Instant,
    slots: [AtomicU64; SLOTS],
}

impl QueuePressure {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            epoch: Instant::now(),
            slots: std::array::from_fn(|_| AtomicU64::new(FREE)),
        })
    }

    /// A slot for a new session, `None` if all are taken.
    pub fn claim(self: &Arc<Self>) -> Option<PressureSlot> {
        let index = self.slots.iter().position(|slot| {
            slot.compare_exchange(FREE, EMPTY, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })?;
        Some(PressureSlot {
            shared: Arc::clone(self),
            index,
        })
    }

    /// The longest any session's oldest frame has been waiting at `now` (zero if none waits).
    #[cfg_attr(not(feature = "screen"), allow(dead_code))]
    pub fn max_wait(&self, now: Instant) -> Duration {
        let now_us = now.saturating_duration_since(self.epoch).as_micros() as u64;
        self.slots
            .iter()
            .map(|slot| slot.load(Ordering::Acquire))
            .filter(|&value| value >= OFFSET)
            .map(|value| Duration::from_micros(now_us.saturating_sub(value - OFFSET)))
            .max()
            .unwrap_or_default()
    }
}

/// One session's slot; freed when dropped.
pub struct PressureSlot {
    shared: Arc<QueuePressure>,
    index: usize,
}

impl PressureSlot {
    /// The oldest frame not yet sent was published at `published`.
    pub fn waiting_since(&self, published: Instant) {
        let us = published
            .saturating_duration_since(self.shared.epoch)
            .as_micros() as u64;
        self.shared.slots[self.index].store(us + OFFSET, Ordering::Release);
    }

    /// Nothing waits: the session sent everything it was given.
    pub fn empty(&self) {
        self.shared.slots[self.index].store(EMPTY, Ordering::Release);
    }
}

impl Drop for PressureSlot {
    fn drop(&mut self) {
        self.shared.slots[self.index].store(FREE, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn test_the_longest_wait_of_all_sessions() {
        let pressure = QueuePressure::new();
        let t0 = pressure.epoch + Duration::from_secs(10);
        let a = pressure.claim().expect("a slot");
        let b = pressure.claim().expect("a slot");
        assert_eq!(pressure.max_wait(t0), Duration::ZERO, "nothing waits");
        a.waiting_since(t0 - 40 * MS);
        b.waiting_since(t0 - 120 * MS);
        assert_eq!(pressure.max_wait(t0), 120 * MS);
        // The wait grows while nothing changes
        assert_eq!(pressure.max_wait(t0 + 30 * MS), 150 * MS);
        b.empty();
        assert_eq!(pressure.max_wait(t0), 40 * MS);
        // A session that leaves frees its slot and stops counting
        drop(a);
        assert_eq!(pressure.max_wait(t0), Duration::ZERO);
        assert_eq!(
            pressure
                .slots
                .iter()
                .filter(|s| s.load(Ordering::Relaxed) == FREE)
                .count(),
            SLOTS - 1
        );
    }

    #[test]
    fn test_slots_run_out_and_come_back() {
        let pressure = QueuePressure::new();
        let held: Vec<PressureSlot> = (0..SLOTS)
            .map(|_| pressure.claim().expect("slot"))
            .collect();
        assert!(pressure.claim().is_none());
        drop(held);
        assert!(pressure.claim().is_some());
    }
}
