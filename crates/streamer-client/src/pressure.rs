//! How long the oldest NAL has been waiting in the sessions' send queues, for the encoder's
//! backpressure (`vaapi_encoder::pacer::FramePacer::poll_under`): each session writes its own
//! slot, the capture thread reads the longest wait. Atomics only, no lock on either side.
//!
//! A session's "queue" is the frames the source published that it has not finished sending:
//! the one its pacer is spreading out, and those behind it in the broadcast channel. Its slot
//! holds when the oldest of them was published (the frame it is on), or that it has none.
//!
//! Only a healthy session counts: connected (a slot is claimed once it is), not closing, and
//! with a receiver report within the last [`HEALTH_WINDOW`] or in its first [`JOIN_GRACE`]. A
//! viewer that died, or whose reports stopped, would otherwise hold every other viewer's frame
//! rate down through the shared encoder. Each slot also holds until when its session counts; a
//! task per session ([`SessionHealth`]) moves it forward with each report.
//!
//! The encoder's side also leaves here when it last put out an IDR, for the proactive one (see
//! `proactive_idr`).
//!
//! The grace (item 46): the browser's first report comes ~1-1.3 s after the stream starts, and
//! until then nothing held the encoder back. The start is at the floor (1.5 Mbit/s, paced at
//! 1.3 x) while the encoder makes ~3.4 Mbit/s at its QP ceiling, so the queue grew past its
//! limit and the session dropped frames until the next SPS at ~1.0-1.1 s in all 7 netem runs
//! of 2026-12-17 (waits of 422-448 ms).

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Sessions with a slot; one beyond these is not counted (and says so once).
pub const SLOTS: usize = 32;
/// A session counts until this long after its latest receiver report.
pub const HEALTH_WINDOW: Duration = Duration::from_secs(3);
/// A session counts for this long from its start, with or without a report.
pub const JOIN_GRACE: Duration = Duration::from_secs(5);
/// How often each session's health is brought up to date.
pub const HEALTH_CHECK: Duration = Duration::from_millis(250);

/// A slot nobody holds.
const FREE: u64 = 0;
/// A session's slot with nothing waiting.
const EMPTY: u64 = 1;
/// Otherwise: microseconds from `epoch` to the oldest frame's publication, plus this.
const OFFSET: u64 = 2;

pub struct QueuePressure {
    epoch: Instant,
    slots: [AtomicU64; SLOTS],
    /// Per slot: until when (microseconds from `epoch`) its session counts; 0: it does not
    counted_until: [AtomicU64; SLOTS],
    /// When the encoder last published an IDR, as a slot's times (FREE: never)
    last_idr: AtomicU64,
}

impl QueuePressure {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            epoch: Instant::now(),
            slots: std::array::from_fn(|_| AtomicU64::new(FREE)),
            counted_until: std::array::from_fn(|_| AtomicU64::new(0)),
            last_idr: AtomicU64::new(FREE),
        })
    }

    /// The encoder published an IDR at `at`.
    #[cfg_attr(not(feature = "screen"), allow(dead_code))]
    pub fn idr_published(&self, at: Instant) {
        self.last_idr
            .store(self.micros(at) + OFFSET, Ordering::Release);
    }

    /// When the encoder last published an IDR.
    pub fn last_idr(&self) -> Option<Instant> {
        match self.last_idr.load(Ordering::Acquire) {
            FREE => None,
            value => Some(self.epoch + Duration::from_micros(value - OFFSET)),
        }
    }

    /// A slot for a new session, `None` if all are taken.
    pub fn claim(self: &Arc<Self>) -> Option<PressureSlot> {
        let index = self.slots.iter().position(|slot| {
            slot.compare_exchange(FREE, EMPTY, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })?;
        // Counted from now for the join's grace; its health moves it on from there
        let until = self.micros(Instant::now() + JOIN_GRACE).max(1);
        self.counted_until[index].store(until, Ordering::Release);
        Some(PressureSlot {
            shared: Arc::clone(self),
            index,
        })
    }

    /// The longest any healthy session's oldest frame has been waiting at `now` (zero if none
    /// waits).
    pub fn max_wait(&self, now: Instant) -> Duration {
        let now_us = self.micros(now);
        self.slots
            .iter()
            .zip(&self.counted_until)
            .filter(|(_, until)| until.load(Ordering::Acquire) > now_us)
            .map(|(slot, _)| slot.load(Ordering::Acquire))
            .filter(|&value| value >= OFFSET)
            .map(|value| Duration::from_micros(now_us.saturating_sub(value - OFFSET)))
            .max()
            .unwrap_or_default()
    }

    fn micros(&self, t: Instant) -> u64 {
        t.saturating_duration_since(self.epoch).as_micros() as u64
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

    /// The session counts until `until` (`None`: not at all).
    pub fn count_until(&self, until: Option<Instant>) {
        let us = until.map_or(0, |t| self.shared.micros(t).max(1));
        self.shared.counted_until[self.index].store(us, Ordering::Release);
    }
}

/// Until when a session that started at `connected` counts in the backpressure:
/// [`HEALTH_WINDOW`] after its latest receiver report, and at least [`JOIN_GRACE`] after its
/// start; never while it is closing.
pub fn counted_until(
    closing: bool,
    last_report: Option<Instant>,
    connected: Instant,
) -> Option<Instant> {
    if closing {
        return None;
    }
    let grace = connected + JOIN_GRACE;
    Some(last_report.map_or(grace, |at| (at + HEALTH_WINDOW).max(grace)))
}

/// One session's health for the backpressure, brought up to date every [`HEALTH_CHECK`].
pub struct SessionHealth {
    connected: Instant,
    logged: bool,
}

impl SessionHealth {
    /// The session connected (and claimed its slot) at `connected`.
    pub fn new(connected: Instant) -> Self {
        Self {
            connected,
            logged: false,
        }
    }

    /// Sets the slot from the session's state at `now`; the first time an open session stops
    /// counting for want of reports, the line to print.
    pub fn update(
        &mut self,
        slot: &PressureSlot,
        closing: bool,
        last_report: Option<Instant>,
        now: Instant,
    ) -> Option<&'static str> {
        let until = counted_until(closing, last_report, self.connected);
        slot.count_until(until);
        let stale = until.is_none_or(|until| now >= until);
        if !closing && stale && !self.logged {
            self.logged = true;
            return Some(
                "video: no receiver report from this viewer for 3 s (or in its first 5 s): its \
                 queue no longer holds back the encoder (backpressure)",
            );
        }
        None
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
    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn test_the_longest_wait_of_all_sessions() {
        let pressure = QueuePressure::new();
        let t0 = pressure.epoch + Duration::from_secs(10);
        let a = pressure.claim().expect("a slot");
        let b = pressure.claim().expect("a slot");
        for slot in [&a, &b] {
            slot.count_until(Some(t0 + Duration::from_secs(60)));
        }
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
    fn test_the_last_idr_published() {
        let pressure = QueuePressure::new();
        assert_eq!(pressure.last_idr(), None);
        let at = pressure.epoch + 1_500 * MS;
        pressure.idr_published(at);
        assert_eq!(pressure.last_idr(), Some(at));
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
    #[test]
    fn test_only_healthy_sessions_count() {
        let pressure = QueuePressure::new();
        let t0 = pressure.epoch + Duration::from_secs(10);
        let slot = pressure.claim().expect("a slot");
        slot.waiting_since(t0 - 200 * MS);
        // Connected at t0, no report yet: counted for the join's 5 s
        slot.count_until(counted_until(false, None, t0));
        assert_eq!(pressure.max_wait(t0 + 4_999 * MS), 5_199 * MS);
        assert_eq!(pressure.max_wait(t0 + 5_000 * MS), Duration::ZERO);
        // A report inside the grace does not shorten it
        slot.count_until(counted_until(false, Some(t0 + SECOND), t0));
        assert_eq!(pressure.max_wait(t0 + 4_999 * MS), 5_199 * MS);
        assert_eq!(pressure.max_wait(t0 + 5_000 * MS), Duration::ZERO);
        // A later one: counted for 3 s after it
        slot.count_until(counted_until(false, Some(t0 + 4 * SECOND), t0));
        assert_eq!(pressure.max_wait(t0 + 6_999 * MS), 7_199 * MS);
        assert_eq!(pressure.max_wait(t0 + 7_000 * MS), Duration::ZERO);
        // Closing: not counted, whatever its reports
        slot.count_until(counted_until(true, Some(t0), t0));
        assert_eq!(pressure.max_wait(t0), Duration::ZERO);
    }

    #[test]
    fn test_a_new_slot_counts_from_its_claim() {
        let pressure = QueuePressure::new();
        let slot = pressure.claim().expect("a slot");
        let claimed = Instant::now();
        slot.waiting_since(claimed);
        assert!(pressure.max_wait(claimed + 200 * MS) >= 200 * MS);
        // Until the join's grace runs out (no health task here to move it on)
        assert_eq!(pressure.max_wait(claimed + JOIN_GRACE + MS), Duration::ZERO);
    }

    #[test]
    fn test_the_first_stale_report_is_logged_once_and_not_while_closing() {
        let pressure = QueuePressure::new();
        let t0 = pressure.epoch + Duration::from_secs(10);
        let slot = pressure.claim().expect("a slot");
        let mut health = SessionHealth::new(t0);
        // No report in the first seconds: counted all the same (the join's grace)
        assert_eq!(health.update(&slot, false, None, t0 + 2 * SECOND), None);
        // Reports, then none for 3 s (and the grace over): reported once
        assert_eq!(
            health.update(&slot, false, Some(t0 + 4 * SECOND), t0 + 6 * SECOND),
            None
        );
        assert!(
            health
                .update(&slot, false, Some(t0 + 4 * SECOND), t0 + 7 * SECOND)
                .is_some()
        );
        assert_eq!(
            health.update(&slot, false, Some(t0 + 4 * SECOND), t0 + 9 * SECOND),
            None
        );
        // No report at all: reported once the grace is over
        let mut silent = SessionHealth::new(t0);
        assert_eq!(silent.update(&slot, false, None, t0 + 4 * SECOND), None);
        assert!(silent.update(&slot, false, None, t0 + 5 * SECOND).is_some());
        // A session that closes is not "stale"
        let mut leaving = SessionHealth::new(t0);
        assert_eq!(
            leaving.update(&slot, true, Some(t0), t0 + 10 * SECOND),
            None
        );
    }

    /// Viewer A's queue stops for 10 s (its viewer died: no more reports), viewer B is fine.
    /// The encoder, polled every frame at 30 fps with the health brought up to date every
    /// 250 ms, stops skipping for A's sake within ~5 s. The longest wait it read at each frame.
    fn stuck_viewer_waits() -> Vec<(Duration, Duration)> {
        let pressure = QueuePressure::new();
        let t0 = pressure.epoch + Duration::from_secs(10);
        let (a, b) = (pressure.claim().expect("a"), pressure.claim().expect("b"));
        let (mut health_a, mut health_b) = (SessionHealth::new(t0), SessionHealth::new(t0));
        // A's last report came just before its queue stopped; B reports every second
        let a_report = t0;
        a.waiting_since(t0);
        let mut waits = Vec::new();
        let mut next_check = t0;
        for frame in 0..300 {
            let now = t0 + Duration::from_millis(frame * 33);
            if now >= next_check {
                let b_report = t0 + Duration::from_secs((now - t0).as_secs());
                health_a.update(&a, false, Some(a_report), now);
                health_b.update(&b, false, Some(b_report), now);
                next_check += HEALTH_CHECK;
            }
            // B sends each frame within 10 ms
            b.waiting_since(now - 10 * MS);
            waits.push((now - t0, pressure.max_wait(now)));
        }
        waits
    }

    #[test]
    fn test_a_stuck_session_stops_holding_the_others_back_within_5_s() {
        let waits = stuck_viewer_waits();
        let last_over_100 = waits
            .iter()
            .filter(|(_, wait)| *wait > 100 * MS)
            .map(|(t, _)| *t)
            .max()
            .expect("A held it back at first");
        assert!(last_over_100 < 5 * SECOND, "{last_over_100:?}");
        // From then on only B's 10 ms counts
        assert!(
            waits
                .iter()
                .filter(|(t, _)| *t > 5 * SECOND)
                .all(|(_, w)| *w == 10 * MS)
        );
    }

    /// The same through the encoder's pacer: it skips while A counts (3 s after its last
    /// report, at least the join's 5 s), and encodes every frame from ~5 s on.
    #[cfg(feature = "vaapi")]
    #[test]
    fn test_a_stuck_session_stops_the_encoder_skipping_within_5_s() {
        use vaapi_encoder::{pacer::FramePacer, schedule::IdrScheduler};
        let mut pacer = FramePacer::new(30, SECOND, IdrScheduler::new(1000, SECOND));
        pacer.set_receivers(true);
        let mut last_skip = None;
        for (t, wait) in stuck_viewer_waits() {
            let now = t + SECOND;
            pacer.frame_arrived(now);
            // A None can also be the 30 fps cap: only the skip counter says skipped
            let skipped = pacer.skipped();
            pacer.poll_under(now, wait);
            if pacer.skipped() > skipped {
                last_skip = Some(t);
            }
        }
        let last_skip = last_skip.expect("skipped while A counted");
        assert!(
            last_skip > SECOND && last_skip < 5 * SECOND,
            "{last_skip:?}"
        );
    }
}
