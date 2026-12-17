//! Decides which frames are IDR: the first one, one every `gop` frames, and on request (a new
//! viewer, or a PLI from a browser that lost the picture) with a minimum interval between them.
//!
//! Times are `Duration`s on one monotonic clock chosen by the caller (the capture clock for the
//! screen source, time since start for the test source).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Why a frame is an IDR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdrCause {
    /// The first frame
    First,
    /// The GOP ran out
    Periodic,
    /// A request, once the minimum interval allowed it
    Requested,
}

/// Why someone asked for an IDR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdrReason {
    /// A viewer's session subscribed (or receivers came back after an idle encoder)
    Join,
    /// A browser's PLI or FIR: it lost the picture
    Viewer,
    /// A session fell behind and dropped frames
    Lag,
    /// A viewer lost packets nothing will resend: before its browser's PLI
    Proactive,
}

impl IdrReason {
    const ALL: [IdrReason; 4] = [
        IdrReason::Join,
        IdrReason::Viewer,
        IdrReason::Lag,
        IdrReason::Proactive,
    ];

    pub fn label(self) -> &'static str {
        match self {
            IdrReason::Join => "viewer joined",
            IdrReason::Viewer => "viewer PLI/FIR",
            IdrReason::Lag => "session fell behind",
            IdrReason::Proactive => "proactive",
        }
    }
}

/// The IDR requests waiting for an IDR, for one log line per IDR that serves them: when the
/// first one came, and how many of each reason were merged into it. Real time (`Instant`), as
/// the line reports wall-clock times.
#[derive(Debug, Default)]
pub struct IdrRequests {
    first: Option<Instant>,
    counts: [u32; 4],
}

impl IdrRequests {
    pub fn record(&mut self, reason: IdrReason, at: Instant) {
        self.first.get_or_insert(at);
        self.counts[reason as usize] += 1;
    }

    /// An IDR was encoded at `at` (wall clock `wall`): the line for the requests it served, if
    /// any, and they are cleared. No address or other identifying data.
    pub fn served(&mut self, cause: IdrCause, at: Instant, wall: SystemTime) -> Option<String> {
        let first = self.first.take()?;
        let counts = std::mem::take(&mut self.counts);
        let waited = at.saturating_duration_since(first);
        let reasons: Vec<String> = IdrReason::ALL
            .iter()
            .zip(counts)
            .filter(|(_, n)| *n > 0)
            .map(|(reason, n)| format!("{} x{n}", reason.label()))
            .collect();
        let unix = |t: SystemTime| {
            t.duration_since(UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64())
        };
        let requested = wall.checked_sub(waited).unwrap_or(wall);
        let served_by = match cause {
            IdrCause::First => "the first IDR",
            IdrCause::Periodic => "a periodic IDR",
            IdrCause::Requested => "a requested IDR",
        };
        Some(format!(
            "keyframe: {} served by {served_by}: requested at {:.3}, encoded at {:.3} ({} ms later)",
            reasons.join(", "),
            unix(requested),
            unix(wall),
            waited.as_millis()
        ))
    }
}

pub struct IdrScheduler {
    gop: u32,
    min_forced_interval: Duration,
    /// Frames emitted since the last IDR, the IDR included.
    since_idr: u32,
    last_idr: Option<Duration>,
    pending: bool,
    /// The first IDR does not start `min_forced_interval` ([`Self::with_first_idr_exempt`])
    first_idr_exempt: bool,
    /// The last IDR was the first one
    last_was_first: bool,
}

impl IdrScheduler {
    /// `gop`: periodic IDR every `gop` frames. `min_forced_interval`: requested IDRs closer than
    /// this to the previous IDR wait until it has passed.
    pub fn new(gop: u32, min_forced_interval: Duration) -> Self {
        Self {
            gop: gop.max(1),
            min_forced_interval,
            since_idr: 0,
            last_idr: None,
            pending: false,
            first_idr_exempt: false,
            last_was_first: false,
        }
    }

    /// A request after the first IDR is served at once, not `min_forced_interval` after it:
    /// the first IDR can be lost to its viewer as a whole (libwebrtc drops an IDR slice that
    /// comes before any SPS and PPS, which reordering brings about), and the viewer then has
    /// no picture at all until the next one.
    pub fn with_first_idr_exempt(mut self) -> Self {
        self.first_idr_exempt = true;
        self
    }

    /// Asks for an IDR as soon as the rate limit allows it.
    pub fn request(&mut self) {
        self.pending = true;
    }

    /// Whether a request is waiting for the rate limit.
    pub fn pending(&self) -> bool {
        self.pending
    }

    /// When a pending request will be served (`None` without one): right away before the first
    /// IDR (and after it with [`Self::with_first_idr_exempt`]), else once `min_forced_interval`
    /// has passed since the last IDR.
    pub fn request_ready_at(&self) -> Option<Duration> {
        self.pending.then(|| match self.last_idr {
            Some(_) if self.first_idr_exempt && self.last_was_first => Duration::ZERO,
            Some(last) => last + self.min_forced_interval,
            None => Duration::ZERO,
        })
    }

    /// Decides the frame about to be encoded at `now`. Any IDR, periodic or requested, restarts
    /// the GOP count and satisfies a pending request.
    pub fn next_is_idr(&mut self, now: Duration) -> bool {
        self.next_idr(now).is_some()
    }

    /// [`Self::next_is_idr`], saying why the frame is an IDR.
    pub fn next_idr(&mut self, now: Duration) -> Option<IdrCause> {
        self.next_idr_allowing(now, true)
    }

    /// [`Self::next_idr`], with requested IDRs held back unless `requested_allowed`: a
    /// request then stays pending (the first and the periodic IDRs are not held).
    pub fn next_idr_allowing(
        &mut self,
        now: Duration,
        requested_allowed: bool,
    ) -> Option<IdrCause> {
        let cause = if self.last_idr.is_none() {
            Some(IdrCause::First)
        } else if self.since_idr >= self.gop {
            Some(IdrCause::Periodic)
        } else if requested_allowed && self.request_ready_at().is_some_and(|ready| now >= ready) {
            Some(IdrCause::Requested)
        } else {
            None
        };
        if cause.is_some() {
            self.since_idr = 0;
            self.last_idr = Some(now);
            self.pending = false;
            self.last_was_first = cause == Some(IdrCause::First);
        }
        self.since_idr += 1;
        cause
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_millis(33);

    /// Runs `frames` frames 33 ms apart starting at `start`, requesting an IDR before the frames
    /// listed in `requests`, and returns the indexes of the IDR frames.
    fn run(
        scheduler: &mut IdrScheduler,
        start: Duration,
        frames: u32,
        requests: &[u32],
    ) -> Vec<u32> {
        (0..frames)
            .filter(|&i| {
                if requests.contains(&i) {
                    scheduler.request();
                }
                scheduler.next_is_idr(start + FRAME * i)
            })
            .collect()
    }

    #[test]
    fn test_next_idr_says_why() {
        let mut s = IdrScheduler::new(3, Duration::from_secs(1));
        assert_eq!(s.next_idr(Duration::ZERO), Some(IdrCause::First));
        assert_eq!(s.next_idr(FRAME), None);
        assert_eq!(s.next_idr(FRAME * 2), None);
        assert_eq!(s.next_idr(FRAME * 3), Some(IdrCause::Periodic));
        s.request();
        // Within the minimum interval: waits
        assert_eq!(s.next_idr(FRAME * 4), None);
        assert_eq!(
            s.next_idr(FRAME * 3 + Duration::from_secs(1)),
            Some(IdrCause::Requested)
        );
    }

    #[test]
    fn test_idr_requests_line_merges_and_clears() {
        let t0 = Instant::now();
        let wall = UNIX_EPOCH + Duration::from_secs(1_000);
        let mut r = IdrRequests::default();
        assert_eq!(
            r.served(IdrCause::Periodic, t0, wall),
            None,
            "nothing asked"
        );
        r.record(IdrReason::Viewer, t0);
        r.record(IdrReason::Viewer, t0 + Duration::from_millis(20));
        r.record(IdrReason::Lag, t0 + Duration::from_millis(30));
        let line = r
            .served(IdrCause::Requested, t0 + Duration::from_millis(870), wall)
            .expect("a line");
        assert_eq!(
            line,
            "keyframe: viewer PLI/FIR x2, session fell behind x1 served by a requested IDR: \
             requested at 999.130, encoded at 1000.000 (870 ms later)"
        );
        assert_eq!(r.served(IdrCause::Periodic, t0, wall), None, "cleared");
    }

    #[test]
    fn test_first_frame_and_every_gop_are_idr() {
        let mut s = IdrScheduler::new(60, Duration::from_secs(1));
        assert_eq!(run(&mut s, Duration::ZERO, 181, &[]), [0, 60, 120, 180]);
    }

    #[test]
    fn test_request_after_the_interval_is_served_on_the_next_frame() {
        let mut s = IdrScheduler::new(60, Duration::from_secs(1));
        // Frame 40 is 1.32 s after the IDR at frame 0
        assert_eq!(run(&mut s, Duration::ZERO, 100, &[40]), [0, 40]);
    }

    #[test]
    fn test_request_too_soon_waits_for_the_interval() {
        let mut s = IdrScheduler::new(60, Duration::from_secs(1));
        // Requested at frame 10 (0.33 s): served at frame 31, the first one at least 1 s later
        let idrs = run(&mut s, Duration::ZERO, 60, &[10]);
        assert_eq!(idrs, [0, 31]);
        assert!(!s.pending());
    }

    #[test]
    fn test_with_the_first_idr_exempt_a_request_after_it_is_served_at_once() {
        let mut s = IdrScheduler::new(60, Duration::from_secs(1)).with_first_idr_exempt();
        // Requested at frame 6 (0.2 s, the first IDR lost to its viewer): served there; the
        // next request (frame 10) waits 1 s from that one, as before
        assert_eq!(run(&mut s, Duration::ZERO, 60, &[6, 10]), [0, 6, 37]);
        // A periodic IDR is no first one: a request after it waits
        let mut s = IdrScheduler::new(5, Duration::from_secs(1)).with_first_idr_exempt();
        assert_eq!(run(&mut s, Duration::ZERO, 8, &[6]), [0, 5]);
        assert!(s.pending());
    }

    #[test]
    fn test_request_ready_at() {
        let second = Duration::from_secs(1);
        let mut s = IdrScheduler::new(60, second);
        assert_eq!(s.request_ready_at(), None, "no request");
        s.request();
        assert_eq!(
            s.request_ready_at(),
            Some(Duration::ZERO),
            "before the first IDR"
        );
        let t = Duration::from_secs(5);
        assert!(s.next_is_idr(t));
        assert_eq!(s.request_ready_at(), None, "served");
        s.request();
        assert_eq!(s.request_ready_at(), Some(t + second));
        assert!(!s.next_is_idr(t + second - Duration::from_millis(1)));
        assert!(s.next_is_idr(t + second));
    }

    #[test]
    fn test_forced_idr_restarts_the_gop() {
        let mut s = IdrScheduler::new(60, Duration::from_secs(1));
        // The periodic IDR moves from 60 to 40 + 60 = 100
        assert_eq!(run(&mut s, Duration::ZERO, 161, &[40]), [0, 40, 100, 160]);
    }

    #[test]
    fn test_periodic_idr_satisfies_a_pending_request() {
        let mut s = IdrScheduler::new(60, Duration::from_secs(10));
        // The request at frame 50 cannot be served (10 s limit), but the periodic IDR at 60 does
        let idrs = run(&mut s, Duration::ZERO, 70, &[50]);
        assert_eq!(idrs, [0, 60]);
        assert!(!s.pending());
    }

    #[test]
    fn test_many_requests_give_at_most_one_idr_per_interval() {
        let mut s = IdrScheduler::new(1000, Duration::from_secs(1));
        let every_frame: Vec<u32> = (0..100).collect();
        // A request before every frame for 3.3 s: one IDR per second (30 frames of 33 ms)
        assert_eq!(
            run(&mut s, Duration::ZERO, 100, &every_frame),
            [0, 31, 62, 93]
        );
    }
}
