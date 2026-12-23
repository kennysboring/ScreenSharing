//! Decides when the screen source encodes and which pts each encoded frame gets.
//!
//! A screen capture only delivers a frame when something changed, so the encoder input surface
//! keeps the last frame and is encoded again when:
//! - a new frame arrived (pts = its capture time), at most `max_fps` times per second; a frame
//!   that comes too soon waits, and a newer one replaces it;
//! - an IDR was requested (new viewer, PLI) and the [`IdrScheduler`] accepts it;
//! - nothing was encoded for `keepalive` (1 s), so the browser keeps receiving frames.
//!
//! With no receivers it is idle: nothing is encoded, not even keepalives. When the first
//! receiver arrives, the first frame is an IDR with pts = now.
//!
//! The PipeWire stream is not paused (`set_active(false)`) while idle: after a pause the input
//! surface holds a picture from before it, and it is not verified that the compositor sends a
//! frame on resume when the screen is static. Pausing would save the compositor's copies;
//! revisit after measuring, e.g. pausing only after a long idle period.
//!
//! A re-encoded frame shows the screen *now*, so it gets pts = now, never the pts of the last
//! capture: with the old pts the RTP timestamp would go back or stand still and the browser
//! would drop or misplace the frame. pts are also strictly increasing, by at least one 90 kHz
//! RTP tick, so two frames never share an RTP timestamp.
//!
//! Backpressure ([`FramePacer::poll_under`]): the caller gives the longest time a NAL has been
//! waiting in the sessions' send queues. Over [`SKIP_ABOVE`] the new frames are not encoded
//! (skipped: the link cannot take them, and encoding them would only make the sessions drop
//! frames until the next keyframe) until it is under [`RESUME_BELOW`]. Skipping before the
//! encoder keeps the reference chain whole, which dropping an encoded P frame does not. A
//! requested IDR waits until the wait is under [`RESUME_BELOW`] (an IDR into a full queue is
//! what keeps it full), but not forever ([`idr_patience`]): a new viewer's 300 ms, a PLI's or
//! a fallen-behind session's 1 s, a proactive one's none, from the request; then it goes out, skipping or not. The
//! first, resume and periodic IDRs and the 1 s keepalive go out as usual (at most one frame a
//! second while skipping).
//!
//! A viewer's session asks for an IDR when it subscribes, and the first receiver also makes the
//! pacer resume with one: two requests for one viewer. They usually end in the same pending
//! request, but one that reaches the pacer only after the IDR began (the capture thread was busy
//! encoding it: ~110 ms on a cold VCE) would bring a second IDR at once, the first IDR being
//! exempt from the interval between forced ones. [`FramePacer::request_keyframe_sent`] drops a
//! join sent before the last IDR began: that IDR is already on its way to the session.
//!
//! Pure logic: `now`, the capture pts and the scheduler use one monotonic clock chosen by the
//! caller (for PipeWire, CLOCK_MONOTONIC: `spa_meta_header.pts` is on it).

use crate::schedule::{IdrCause, IdrReason, IdrScheduler};
use std::time::Duration;

/// One 90 kHz RTP tick (11 111.1 ns), rounded up: pts this far apart give different RTP
/// timestamps.
pub const MIN_PTS_STEP: Duration = Duration::from_nanos(11_112);

/// Longest time without a frame while someone watches.
pub const KEEPALIVE: Duration = Duration::from_secs(1);
/// New frames are skipped once a NAL has waited longer than this in a session's queue...
pub const SKIP_ABOVE: Duration = Duration::from_millis(100);
/// ...until the longest wait is under this; a requested IDR also waits for it.
pub const RESUME_BELOW: Duration = Duration::from_millis(33);
/// While a requested IDR is held, how often [`FramePacer::next_wakeup`] asks to be polled again.
pub const HELD_IDR_RECHECK: Duration = Duration::from_millis(10);
/// A request without a reason ([`FramePacer::request_keyframe`]) waits at most this long.
pub const DEFAULT_IDR_PATIENCE: Duration = Duration::from_secs(1);

/// The longest a requested IDR waits for the sessions' queues: a new viewer has nothing to show
/// until its IDR, so 300 ms; a PLI or a session that fell behind already lost the picture and
/// its IDR would land in the full queue, 1 s. A proactive one already waited for the queues
/// before it was asked for (by its own rule: under 100 ms, 1 s at most): no more.
pub fn idr_patience(reason: IdrReason) -> Duration {
    match reason {
        IdrReason::Join => Duration::from_millis(300),
        IdrReason::Viewer | IdrReason::Lag => Duration::from_secs(1),
        IdrReason::Proactive => Duration::ZERO,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    NewFrame,
    Keyframe,
    Keepalive,
    /// First frame after an idle period: an IDR for the receivers that just arrived
    Resume,
}

/// Encode the input surface now, with this pts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encode {
    pub pts: Duration,
    pub idr: bool,
    /// Why it is an IDR (`None` when it is not)
    pub idr_cause: Option<IdrCause>,
    pub reason: Reason,
}

pub struct FramePacer {
    min_interval: Duration,
    keepalive: Duration,
    idrs: IdrScheduler,
    /// Capture pts of a frame in the input surface that was not encoded yet
    pending_frame: Option<Duration>,
    last_encode: Option<Duration>,
    last_pts: Option<Duration>,
    /// No receivers: nothing is encoded, not even keepalives
    idle: bool,
    /// Receivers came back and the IDR for them has not been sent yet
    resuming: bool,
    /// Backpressure: skipping new frames (see the module documentation)
    skipping: bool,
    /// New frames skipped, in all
    skipped: u64,
    /// Requested IDRs that had to wait for the queues, in all; and whether the pending request
    /// was already counted
    idrs_held: u64,
    held_counted: bool,
    /// While a requested IDR is held: poll again from this time
    recheck_at: Option<Duration>,
    /// The pending request: since when, and the shortest patience among its reasons
    idr_requested_at: Option<Duration>,
    idr_patience: Option<Duration>,
    /// When the last IDR was decided (its encode began right after)
    last_idr_at: Option<Duration>,
}

impl FramePacer {
    /// Starts idle: nothing is encoded until [`Self::set_receivers`] reports a receiver.
    pub fn new(max_fps: u32, keepalive: Duration, idrs: IdrScheduler) -> Self {
        Self {
            min_interval: Duration::from_secs(1) / max_fps.max(1),
            keepalive,
            idrs,
            pending_frame: None,
            last_encode: None,
            last_pts: None,
            idle: true,
            resuming: false,
            skipping: false,
            skipped: 0,
            idrs_held: 0,
            held_counted: false,
            recheck_at: None,
            idr_requested_at: None,
            idr_patience: None,
            last_idr_at: None,
        }
    }

    /// New frames skipped because of the sessions' queues, in all.
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// Requested IDRs that waited for the sessions' queues, in all.
    pub fn idrs_held(&self) -> u64 {
        self.idrs_held
    }

    /// Whether new frames are being skipped now.
    pub fn is_skipping(&self) -> bool {
        self.skipping
    }

    /// Whether anyone receives the frames. With nobody, the pacer goes idle; when the first
    /// receiver arrives, it asks for an IDR and sends nothing before it.
    pub fn set_receivers(&mut self, any: bool) {
        if any && self.idle {
            // The new receivers can decode nothing before an IDR. Their own keyframe request
            // usually comes too; both end in the same pending request.
            self.idrs.request();
            self.resuming = true;
        }
        self.idle = !any;
    }

    /// No receivers: the caller can also skip preparing frames (upload, VPP).
    pub fn is_idle(&self) -> bool {
        self.idle
    }

    /// A new frame, captured at `capture_pts`, is now in the input surface. It replaces a frame
    /// still waiting for the fps cap: that one was overwritten.
    pub fn frame_arrived(&mut self, capture_pts: Duration) {
        self.pending_frame = Some(capture_pts);
    }

    /// A session asked for an IDR; held for the queues at most [`DEFAULT_IDR_PATIENCE`] from
    /// the first poll that sees it.
    pub fn request_keyframe(&mut self) {
        self.idrs.request();
        self.idr_patience = Some(
            self.idr_patience
                .map_or(DEFAULT_IDR_PATIENCE, |p| p.min(DEFAULT_IDR_PATIENCE)),
        );
    }

    /// A session asked for an IDR at `now` because of `reason`; held for the queues at most
    /// [`idr_patience`] of it (the shortest of the pending requests' wins).
    pub fn request_keyframe_for(&mut self, reason: IdrReason, now: Duration) {
        self.idrs.request();
        let patience = idr_patience(reason);
        // The deadline of this request, against the pending one's
        let pending = self
            .idr_requested_at
            .zip(self.idr_patience)
            .map(|(at, p)| at + p);
        let deadline = pending.map_or(now + patience, |d| d.min(now + patience));
        self.idr_requested_at = Some(now);
        self.idr_patience = Some(deadline.saturating_sub(now));
    }

    /// [`Self::request_keyframe_for`] for a request sent at `sent` (the same clock): a join
    /// sent before the last IDR began is dropped, as that IDR serves it (the session subscribes
    /// before it asks, so it gets every frame encoded after). Whether it was taken.
    pub fn request_keyframe_sent(
        &mut self,
        reason: IdrReason,
        sent: Duration,
        now: Duration,
    ) -> bool {
        if reason == IdrReason::Join && self.last_idr_at.is_some_and(|idr| sent < idr) {
            return false;
        }
        self.request_keyframe_for(reason, now);
        true
    }

    fn has_picture(&self) -> bool {
        self.last_encode.is_some() || self.pending_frame.is_some()
    }

    /// When a pending IDR request will be accepted (now if none is pending).
    fn idr_ready_at(&self) -> Duration {
        self.idrs.request_ready_at().unwrap_or(Duration::ZERO)
    }

    /// What to do at `now`: `Some` means encode the input surface now. Call it after every
    /// event and when the timer set from [`Self::next_wakeup`] fires. Without backpressure.
    pub fn poll(&mut self, now: Duration) -> Option<Encode> {
        self.poll_under(now, Duration::ZERO)
    }

    /// [`Self::poll`] while the longest wait in the sessions' send queues is `queue_wait` (see
    /// the module documentation).
    pub fn poll_under(&mut self, now: Duration, queue_wait: Duration) -> Option<Encode> {
        if self.skipping {
            self.skipping = queue_wait >= RESUME_BELOW;
        } else {
            self.skipping = queue_wait > SKIP_ABOVE;
        }
        // A pending request's patience runs from when it came (or from now, if it came without
        // a time)
        if self.idrs.pending() {
            self.idr_requested_at.get_or_insert(now);
        }
        let out_of_patience = self.idrs.pending()
            && self
                .idr_requested_at
                .zip(self.idr_patience)
                .is_some_and(|(at, patience)| now >= at + patience);
        let idr_allowed = queue_wait < RESUME_BELOW || out_of_patience;
        self.recheck_at = None;
        if self.idle {
            return None;
        }
        let allowed = self
            .last_encode
            .is_none_or(|last| now >= last + self.min_interval);
        if !allowed {
            return None;
        }
        let (pts, reason) = if self.resuming {
            // Wait for a picture, then for the scheduler to accept the IDR
            if !self.has_picture() || now < self.idr_ready_at() {
                return None;
            }
            self.resuming = false;
            // Whatever the surface holds (a frame captured while idle, or the last one sent)
            // is the screen now; its capture pts may be minutes old, and with it the next
            // frame's RTP timestamp would jump ahead of its arrival
            self.pending_frame = None;
            (now, Reason::Resume)
        } else if let Some(capture_pts) = self.pending_frame.take() {
            let idr_due = out_of_patience
                && self
                    .idrs
                    .request_ready_at()
                    .is_some_and(|ready| now >= ready);
            if self.skipping && !idr_due {
                self.skipped += 1;
                self.note_held_idr(now);
                return None;
            }
            (capture_pts, Reason::NewFrame)
        } else {
            let last = self.last_encode?;
            let idr_ready = self
                .idrs
                .request_ready_at()
                .is_some_and(|ready| now >= ready);
            if idr_ready && idr_allowed {
                (now, Reason::Keyframe)
            } else if now >= last + self.keepalive {
                (now, Reason::Keepalive)
            } else {
                self.note_held_idr(now);
                return None;
            }
        };
        // A frame captured before the last keepalive, or a capture clock slightly ahead of
        // `now`, must not make the pts go back or repeat
        let pts = match self.last_pts {
            Some(last_pts) if pts < last_pts + MIN_PTS_STEP => last_pts + MIN_PTS_STEP,
            _ => pts,
        };
        self.last_encode = Some(now);
        self.last_pts = Some(pts);
        // The resume IDR is for receivers that have nothing yet: never held
        let idr_cause = self
            .idrs
            .next_idr_allowing(now, idr_allowed || reason == Reason::Resume);
        if idr_cause.is_some() {
            self.last_idr_at = Some(now);
            self.held_counted = false;
            self.idr_requested_at = None;
            self.idr_patience = None;
        } else {
            self.note_held_idr(now);
        }
        Some(Encode {
            pts,
            idr: idr_cause.is_some(),
            idr_cause,
            reason,
        })
    }

    /// A requested IDR is ready but held for the queues: count it once, and poll again soon.
    fn note_held_idr(&mut self, now: Duration) {
        if self
            .idrs
            .request_ready_at()
            .is_some_and(|ready| now >= ready)
        {
            if !self.held_counted {
                self.idrs_held += 1;
                self.held_counted = true;
            }
            self.recheck_at = Some(now + HELD_IDR_RECHECK);
        }
    }

    /// When [`Self::poll`] can next return `Some` if no event comes first; `None` while idle or
    /// while waiting for the first frame.
    pub fn next_wakeup(&self) -> Option<Duration> {
        if self.idle || !self.has_picture() {
            return None;
        }
        let allowed = self
            .last_encode
            .map_or(Duration::ZERO, |last| last + self.min_interval);
        if self.resuming {
            return Some(self.idr_ready_at().max(allowed));
        }
        let Some(last) = self.last_encode else {
            return Some(Duration::ZERO);
        };
        if self.pending_frame.is_some() {
            return Some(allowed);
        }
        let mut deadline = last + self.keepalive;
        if let Some(ready) = self.idrs.request_ready_at() {
            // A held IDR: not before the recheck (it would be polled in a loop)
            deadline = deadline.min(self.recheck_at.map_or(ready, |at| ready.max(at)));
        }
        Some(deadline.max(allowed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const SECOND: Duration = Duration::from_secs(1);

    /// 60 fps cap, 1 s keepalive, periodic IDR every 120 frames, forced IDRs 1 s apart; idle.
    fn idle_pacer() -> FramePacer {
        FramePacer::new(60, SECOND, IdrScheduler::new(120, SECOND))
    }

    /// The same with a receiver watching from the start.
    fn pacer() -> FramePacer {
        let mut p = idle_pacer();
        p.set_receivers(true);
        p
    }

    fn rtp_ticks(pts: Duration) -> u128 {
        pts.as_nanos() * 90_000 / 1_000_000_000
    }

    #[test]
    fn test_nothing_before_the_first_frame() {
        let mut p = pacer();
        p.request_keyframe();
        assert_eq!(p.poll(5 * SECOND), None);
        assert_eq!(p.next_wakeup(), None);

        p.frame_arrived(5 * SECOND);
        assert_eq!(p.next_wakeup(), Some(Duration::ZERO));
        // The first frame is the resume IDR: sent now, whenever it was captured
        let first = p.poll(5 * SECOND + MS).unwrap();
        assert_eq!(first.pts, 5 * SECOND + MS);
        assert!(first.idr);
        assert_eq!(first.reason, Reason::Resume);
    }

    #[test]
    fn test_keepalive_on_a_static_screen_gets_the_current_time() {
        let mut p = pacer();
        let capture = 10 * SECOND;
        p.frame_arrived(capture);
        p.poll(capture + 2 * MS).unwrap();

        assert_eq!(p.next_wakeup(), Some(capture + 2 * MS + SECOND));
        assert_eq!(p.poll(capture + 500 * MS), None);
        let now = capture + 2 * MS + SECOND;
        let keepalive = p.poll(now).unwrap();
        assert_eq!(keepalive.reason, Reason::Keepalive);
        assert_eq!(keepalive.pts, now, "now, not the last capture pts");
        assert!(!keepalive.idr);

        let later = p.poll(now + SECOND).unwrap();
        assert_eq!(later.pts, now + SECOND);
    }

    #[test]
    fn test_forced_idr_on_a_static_screen_gets_the_current_time() {
        let mut p = pacer();
        let capture = 10 * SECOND;
        p.frame_arrived(capture);
        assert!(p.poll(capture).unwrap().idr);

        // A viewer joins 3 s later; the screen has not changed since `capture`
        let now = capture + 3 * SECOND;
        p.request_keyframe();
        let idr = p.poll(now).unwrap();
        assert_eq!(idr.reason, Reason::Keyframe);
        assert!(idr.idr);
        assert_eq!(idr.pts, now);
    }

    #[test]
    fn test_forced_idr_too_soon_waits_for_the_scheduler() {
        let mut p = pacer();
        p.frame_arrived(Duration::ZERO);
        assert!(p.poll(Duration::ZERO).unwrap().idr);

        // Requested 300 ms after the first IDR: served 1 s after it, with that pts
        p.request_keyframe();
        assert_eq!(p.poll(300 * MS), None);
        assert_eq!(p.next_wakeup(), Some(SECOND));
        let idr = p.poll(SECOND).unwrap();
        assert_eq!(
            (idr.reason, idr.idr, idr.pts),
            (Reason::Keyframe, true, SECOND)
        );
    }

    #[test]
    fn test_max_fps_defers_a_frame_and_keeps_the_newest() {
        let mut p = pacer();
        p.frame_arrived(Duration::ZERO);
        p.poll(Duration::ZERO).unwrap();

        // Two frames within one 60 fps interval (16.67 ms): the second overwrote the first
        p.frame_arrived(5 * MS);
        assert_eq!(p.poll(5 * MS), None);
        p.frame_arrived(10 * MS);
        let allowed = SECOND / 60;
        assert_eq!(p.next_wakeup(), Some(allowed));
        assert_eq!(p.poll(allowed - Duration::from_nanos(1)), None);
        let frame = p.poll(allowed).unwrap();
        assert_eq!(frame.reason, Reason::NewFrame);
        assert_eq!(frame.pts, 10 * MS, "the newest capture keeps its own time");
        assert_eq!(p.poll(allowed + SECOND / 2), None, "nothing new to send");
    }

    #[test]
    fn test_late_frame_older_than_the_keepalive_is_moved_after_it() {
        let mut p = pacer();
        p.frame_arrived(Duration::ZERO);
        p.poll(Duration::ZERO).unwrap();
        let keepalive = p.poll(SECOND).unwrap();
        assert_eq!(keepalive.pts, SECOND);

        // Captured just before the keepalive but delivered after it
        p.frame_arrived(SECOND - MS);
        let frame = p.poll(SECOND + 20 * MS).unwrap();
        assert_eq!(frame.pts, SECOND + MIN_PTS_STEP);
        assert!(rtp_ticks(frame.pts) > rtp_ticks(keepalive.pts));
    }

    #[test]
    fn test_pts_strictly_increase_through_keepalives_idrs_and_frames() {
        let mut p = pacer();
        let mut out = Vec::new();
        // 1 ms steps for 6 s: a burst of frames, a static screen with keepalives, a viewer
        // joining during it, a frame stamped slightly in the future, then a frame captured
        // before the keepalive that went out ahead of it
        for ms in 0..6000u32 {
            let now = ms * MS;
            match ms {
                0..=99 => p.frame_arrived(now),
                1500 => p.request_keyframe(),
                3000 => p.frame_arrived(now + 3 * MS),
                5005 => p.frame_arrived(now - 10 * MS),
                _ => {}
            }
            if let Some(encode) = p.poll(now) {
                out.push(encode);
            }
        }

        for pair in out.windows(2) {
            assert!(pair[1].pts > pair[0].pts, "{pair:?}");
            assert!(rtp_ticks(pair[1].pts) > rtp_ticks(pair[0].pts), "{pair:?}");
        }
        let static_screen: Vec<_> = out
            .iter()
            .filter(|e| e.reason != Reason::NewFrame)
            .map(|e| (e.reason, e.idr, e.pts.as_millis()))
            .collect();
        assert_eq!(
            static_screen,
            [
                (Reason::Resume, true, 0),
                // 1 s after the last frame of the burst was sent (at 102 ms, the 60 fps cap)
                (Reason::Keepalive, false, 1102),
                (Reason::Keyframe, true, 1500),
                (Reason::Keepalive, false, 2500),
                // After the frame sent at 3000 ms with pts 3003 ms
                (Reason::Keepalive, false, 4000),
                (Reason::Keepalive, false, 5000),
            ],
            "re-encoded frames carry the time they were sent"
        );
        let late = out.last().unwrap();
        assert_eq!(late.reason, Reason::NewFrame);
        assert_eq!(
            late.pts,
            5 * SECOND + MIN_PTS_STEP,
            "moved after the keepalive"
        );
    }

    #[test]
    fn test_idle_without_receivers_encodes_nothing() {
        let mut p = idle_pacer();
        assert!(p.is_idle());
        // Frames, a keyframe request and many keepalive periods: nothing goes out
        for ms in (0..5000u32).step_by(10) {
            p.frame_arrived(ms * MS);
            if ms == 1000 {
                p.request_keyframe();
            }
            assert_eq!(p.poll(ms * MS), None, "at {ms} ms");
            assert_eq!(p.next_wakeup(), None, "no timer while idle");
        }
    }

    #[test]
    fn test_no_keepalive_while_idle() {
        let mut p = pacer();
        p.frame_arrived(Duration::ZERO);
        p.poll(Duration::ZERO).unwrap();

        // The last receiver leaves before the first keepalive is due
        p.set_receivers(false);
        assert!(p.is_idle());
        assert_eq!(p.next_wakeup(), None);
        for ms in (0..10_000u32).step_by(10) {
            assert_eq!(p.poll(ms * MS), None, "at {ms} ms");
        }
    }

    #[test]
    fn test_first_receiver_resumes_with_an_idr() {
        let mut p = pacer();
        p.frame_arrived(Duration::ZERO);
        p.poll(Duration::ZERO).unwrap();
        p.set_receivers(false);
        p.frame_arrived(3 * SECOND); // the screen changed while nobody watched

        // A viewer subscribes at 10 s: its keyframe request and the receiver show up together
        let now = 10 * SECOND;
        p.request_keyframe();
        p.set_receivers(true);
        assert!(!p.is_idle());
        // 1 s after the last IDR, long past: due at once
        assert_eq!(p.next_wakeup(), Some(SECOND));
        let resume = p.poll(now).unwrap();
        assert_eq!(
            resume,
            Encode {
                pts: now,
                idr: true,
                // The GOP counts frames, few since the last IDR: the request's IDR
                idr_cause: Some(crate::schedule::IdrCause::Requested),
                reason: Reason::Resume
            }
        );

        // One IDR serves both requests; then frames and keepalives as usual
        p.frame_arrived(now + 20 * MS);
        let next = p.poll(now + 20 * MS).unwrap();
        assert_eq!((next.reason, next.idr), (Reason::NewFrame, false));
        let keepalive = p.poll(now + 20 * MS + SECOND).unwrap();
        assert_eq!(
            (keepalive.reason, keepalive.idr),
            (Reason::Keepalive, false)
        );
    }

    /// E2-20261223-141955: the first receiver resumes the pacer at 0 (its IDR is the first one),
    /// the session's join was sent just before; the capture thread takes that join only at
    /// 110 ms, after the 109 ms encode. One IDR, not two 8 ms apart.
    #[test]
    fn test_a_join_sent_before_the_first_idr_began_brings_no_second_one() {
        let start = 50 * SECOND;
        let gop = || IdrScheduler::new(120, SECOND).with_first_idr_exempt();
        let idrs = |stamped: bool| {
            let mut p = FramePacer::new(30, SECOND, gop());
            p.frame_arrived(start - 2 * SECOND);
            let sent = start - 100 * Duration::from_micros(1);
            p.set_receivers(true);
            let first = p.poll(start).expect("the resume IDR");
            assert_eq!(
                (first.idr_cause, first.reason),
                (Some(IdrCause::First), Reason::Resume)
            );
            // The encode took 109 ms; the join is taken at 110 ms
            let taken = start + 110 * MS;
            if stamped {
                assert!(!p.request_keyframe_sent(IdrReason::Join, sent, taken));
            } else {
                p.request_keyframe_for(IdrReason::Join, taken);
            }
            let mut idrs = vec![Duration::ZERO];
            for i in 0..60 {
                let t = taken + i * 33 * MS;
                p.frame_arrived(t);
                if p.poll(t).is_some_and(|e| e.idr) {
                    idrs.push(t - start);
                }
            }
            idrs
        };
        assert_eq!(
            idrs(false),
            [Duration::ZERO, 110 * MS],
            "as before: a second IDR"
        );
        assert_eq!(idrs(true), [Duration::ZERO], "the join sent before it: one");
    }

    #[test]
    fn test_a_join_sent_once_the_idr_began_is_served_and_so_is_any_other_request() {
        let start = 50 * SECOND;
        let first_exempt = || {
            let mut p = FramePacer::new(
                30,
                SECOND,
                IdrScheduler::new(120, SECOND).with_first_idr_exempt(),
            );
            p.frame_arrived(start - 2 * SECOND);
            p.set_receivers(true);
            assert!(p.poll(start).expect("the resume IDR").idr);
            p
        };
        let next_idr = |p: &mut FramePacer, from: Duration| {
            (0..60)
                .map(|i| from + i * 33 * MS)
                .find(|&t| {
                    p.frame_arrived(t);
                    p.poll(t).is_some_and(|e| e.idr)
                })
                .map(|t| t - from)
        };
        // Sent once the IDR began: kept, as the stamp cannot tell whether the session had
        // subscribed in time for it
        let mut p = first_exempt();
        assert!(p.request_keyframe_sent(IdrReason::Join, start + MS, start + 110 * MS));
        assert_eq!(next_idr(&mut p, start + 110 * MS), Some(Duration::ZERO));
        // A PLI is never dropped, however early it was sent
        for reason in [IdrReason::Viewer, IdrReason::Lag, IdrReason::Proactive] {
            let mut p = first_exempt();
            assert!(
                p.request_keyframe_sent(reason, start - MS, start + 110 * MS),
                "{reason:?}"
            );
            assert_eq!(
                next_idr(&mut p, start + 110 * MS),
                Some(Duration::ZERO),
                "{reason:?}"
            );
        }
        // Before any IDR, a join is a join
        let mut p = FramePacer::new(30, SECOND, IdrScheduler::new(120, SECOND));
        p.set_receivers(true);
        assert!(p.request_keyframe_sent(IdrReason::Join, start - SECOND, start));
    }

    #[test]
    fn test_resume_waits_for_the_idr_interval_and_sends_nothing_before() {
        let mut p = pacer();
        p.frame_arrived(Duration::ZERO);
        assert!(p.poll(Duration::ZERO).unwrap().idr);
        p.set_receivers(false);

        // Back 400 ms after the last IDR: the 1 s limit holds it until 1 s, and no P-frame
        // (useless to receivers that have no IDR yet) goes out in between
        p.set_receivers(true);
        assert_eq!(p.next_wakeup(), Some(SECOND));
        for ms in (400..1000u32).step_by(10) {
            p.frame_arrived(ms * MS);
            assert_eq!(p.poll(ms * MS), None, "at {ms} ms");
        }
        let resume = p.poll(SECOND).unwrap();
        assert_eq!(
            (resume.reason, resume.idr, resume.pts),
            (Reason::Resume, true, SECOND)
        );
    }

    #[test]
    fn test_pts_strictly_increase_after_an_idle_period() {
        let mut p = pacer();
        let mut out = Vec::new();
        // Active 0-2 s with frames whose capture clock runs 30 ms ahead, idle 2-2.01 s with a
        // frame captured meanwhile, active again with frames and a static screen until 6 s
        for ms in 0..6000u32 {
            let now = ms * MS;
            match ms {
                0..=1999 if ms % 33 == 0 => p.frame_arrived(now + 30 * MS),
                2000 => p.set_receivers(false),
                2005 => p.frame_arrived(now),
                2010 => {
                    p.request_keyframe();
                    p.set_receivers(true);
                }
                2100..=2400 if ms % 33 == 0 => p.frame_arrived(now),
                _ => {}
            }
            if let Some(encode) = p.poll(now) {
                assert!(!(2000..2010).contains(&ms), "encoded while idle at {ms} ms");
                out.push((ms, encode));
            }
        }

        for pair in out.windows(2) {
            let (a, b) = (pair[0].1, pair[1].1);
            assert!(b.pts > a.pts, "{pair:?}");
            assert!(rtp_ticks(b.pts) > rtp_ticks(a.pts), "{pair:?}");
        }
        let resumes: Vec<_> = out
            .iter()
            .filter(|(_, e)| e.reason == Reason::Resume)
            .collect();
        assert_eq!(resumes.len(), 2, "at start and after the idle period");
        let (ms, resume) = resumes[1];
        assert_eq!(*ms, 2010);
        assert!(resume.idr);
        // `now` (2010 ms) is behind the last pts (frame at 1980 ms stamped 2010 ms): moved past
        let before = out.iter().rev().find(|(m, _)| *m < 2000).unwrap().1;
        assert_eq!(resume.pts, before.pts + MIN_PTS_STEP);
        assert!(
            out.iter()
                .any(|(m, e)| *m > 2400 && e.reason == Reason::Keepalive),
            "keepalives come back after the idle period"
        );
    }
    /// A pacer at 30 fps with a picture encoded at `start` (the first IDR), a periodic IDR
    /// every `gop` frames.
    fn running(start: Duration, gop: u32) -> FramePacer {
        let mut p = FramePacer::new(30, SECOND, IdrScheduler::new(gop, SECOND));
        p.set_receivers(true);
        p.frame_arrived(start);
        assert!(p.poll(start).unwrap().idr);
        p
    }

    /// A new frame at `at`, polled with the sessions' longest wait `wait_ms`.
    fn frame_under(p: &mut FramePacer, at: Duration, wait_ms: u64) -> Option<Encode> {
        p.frame_arrived(at);
        p.poll_under(at, Duration::from_millis(wait_ms))
    }

    #[test]
    fn test_backpressure_skips_over_100_ms_until_under_33_ms() {
        let mut p = running(SECOND, 1000);
        let frame = 34 * MS;
        let mut t = SECOND;
        let mut encoded = Vec::new();
        // The longest wait as the frames come: rising over 100 ms, falling under 33
        for wait in [0, 50, 101, 150, 90, 40, 33, 32, 60, 99, 100, 101] {
            t += frame;
            encoded.push(frame_under(&mut p, t, wait).is_some());
        }
        assert_eq!(
            encoded,
            [
                true, true, false, false, false, false, false, true, true, true, true, false
            ]
        );
        assert_eq!(p.skipped(), 6);
        assert!(p.is_skipping());
    }

    #[test]
    fn test_a_requested_idr_waits_for_the_queues() {
        let mut p = running(SECOND, 1000);
        let mut t = 3 * SECOND;
        p.request_keyframe();
        // 50 ms of queue: not skipping (never over 100), but the IDR waits; the frames go as P
        for wait in [50, 40, 33] {
            t += 34 * MS;
            let e = frame_under(&mut p, t, wait).expect("encoded");
            assert!(!e.idr, "held at {wait} ms");
        }
        assert_eq!(p.idrs_held(), 1, "one request, counted once");
        // Past the fps cap with nothing new: still held, and polled again only after the
        // recheck interval, not in a loop (the request was ready long ago)
        t += 40 * MS;
        assert_eq!(p.poll_under(t, 50 * MS), None);
        let wakeup = p.next_wakeup().expect("a wakeup");
        assert_eq!(wakeup, t + HELD_IDR_RECHECK);
        // Under 33 ms: the IDR goes, at once (no new frame needed)
        t += HELD_IDR_RECHECK;
        let e = p.poll_under(t, 32 * MS).expect("the IDR");
        assert!(e.idr);
        assert_eq!(e.idr_cause, Some(IdrCause::Requested));
        assert_eq!(e.reason, Reason::Keyframe);
        // A later request is counted again if held
        p.request_keyframe();
        t += 2 * SECOND;
        assert!(!frame_under(&mut p, t, 80).expect("P").idr);
        assert_eq!(p.idrs_held(), 2);
    }

    #[test]
    fn test_periodic_idrs_and_keepalives_are_not_held() {
        // A GOP of 3 frames under 60 ms of queue: the periodic IDR still comes
        let mut p = running(SECOND, 3);
        let mut t = SECOND;
        let idrs: Vec<bool> = (0..6)
            .map(|_| {
                t += 34 * MS;
                frame_under(&mut p, t, 60).expect("encoded").idr
            })
            .collect();
        assert_eq!(idrs, [false, false, true, false, false, true]);
        // Skipping (200 ms) on a still screen: the keepalive still goes after 1 s
        let mut still = running(SECOND, 1000);
        assert_eq!(frame_under(&mut still, SECOND + 34 * MS, 200), None);
        let keepalive = still.poll_under(2 * SECOND, 200 * MS).expect("keepalive");
        assert_eq!(keepalive.reason, Reason::Keepalive);
        assert!(!keepalive.idr);
    }

    #[test]
    fn test_the_resume_idr_is_never_held() {
        let mut p = idle_pacer();
        p.set_receivers(true);
        p.frame_arrived(SECOND);
        // Even with a full queue somewhere (it cannot be: no receivers before)
        let first = p.poll_under(SECOND + MS, 500 * MS).expect("resume");
        assert!(first.idr);
        assert_eq!(first.reason, Reason::Resume);
    }
    /// Frames every 34 ms from `from` (a new frame each), polled under `wait_ms`, until the
    /// first IDR: its time, and how many frames were encoded and skipped before it.
    fn until_idr(p: &mut FramePacer, from: Duration, wait_ms: u64) -> (Duration, u32, u64) {
        let skipped = p.skipped();
        let mut encoded = 0;
        let mut t = from;
        for _ in 0..100 {
            t += 34 * MS;
            if let Some(e) = frame_under(p, t, wait_ms) {
                if e.idr {
                    return (t - from, encoded, p.skipped() - skipped);
                }
                encoded += 1;
            }
        }
        panic!("no IDR in 3.4 s");
    }

    #[test]
    fn test_a_joining_viewers_idr_waits_at_most_300_ms() {
        // The queues full (200 ms: skipping): the new viewer's IDR goes on the first frame
        // after 300 ms anyway, not skipped
        let mut p = running(SECOND, 1000);
        let t = 3 * SECOND;
        p.request_keyframe_for(IdrReason::Join, t);
        let (after, encoded, skipped) = until_idr(&mut p, t, 200);
        assert_eq!(after, 306 * MS, "the first frame from 300 ms");
        assert_eq!((encoded, skipped), (0, 8));
        assert!(p.is_skipping(), "still skipping after it");
    }

    #[test]
    fn test_a_pli_or_a_lagging_sessions_idr_waits_at_most_1_s() {
        for reason in [IdrReason::Viewer, IdrReason::Lag] {
            // 60 ms of queue: not skipping, but too full for an IDR: P frames for 1 s
            let mut p = running(SECOND, 1000);
            let t = 3 * SECOND;
            p.request_keyframe_for(reason, t);
            let (after, encoded, skipped) = until_idr(&mut p, t, 60);
            assert_eq!(after, 1020 * MS, "{reason:?}");
            assert_eq!((encoded, skipped), (29, 0), "{reason:?}");
            assert_eq!(p.idrs_held(), 1);
        }
    }

    #[test]
    fn test_a_proactive_idr_goes_on_the_next_frame_whatever_the_queues() {
        let mut p = running(SECOND, 1000);
        let t = 3 * SECOND;
        p.request_keyframe_for(IdrReason::Proactive, t);
        let (after, encoded, _) = until_idr(&mut p, t, 200);
        assert_eq!((after, encoded), (34 * MS, 0));
    }

    #[test]
    fn test_the_shortest_patience_of_the_pending_requests_wins() {
        // A PLI (1 s), then a viewer joins 500 ms later (300 ms): the IDR goes at 800 ms
        let mut p = running(SECOND, 1000);
        let t = 3 * SECOND;
        p.request_keyframe_for(IdrReason::Viewer, t);
        let mut now = t;
        for _ in 0..14 {
            now += 34 * MS;
            assert!(!frame_under(&mut p, now, 60).expect("P").idr);
        }
        p.request_keyframe_for(IdrReason::Join, t + 500 * MS);
        let (after, _, _) = until_idr(&mut p, now, 60);
        assert_eq!(now + after, t + 816 * MS);
        // And the next request starts its own count
        p.request_keyframe_for(IdrReason::Viewer, 5 * SECOND);
        let (after, _, _) = until_idr(&mut p, 5 * SECOND, 60);
        assert_eq!(after, 1020 * MS);
    }

    #[test]
    fn test_a_held_idr_goes_without_a_new_frame_when_its_time_is_up() {
        // A still screen (no new frames) and full queues: the IDR goes at 300 ms on a recheck
        let mut p = running(SECOND, 1000);
        let t = 3 * SECOND;
        p.request_keyframe_for(IdrReason::Join, t);
        let mut now = t;
        let mut polls = 0;
        let idr = loop {
            now = p.next_wakeup().expect("a wakeup").max(now);
            polls += 1;
            // A keepalive may go first (nothing was encoded for 2 s); then the IDR
            if let Some(e) = p.poll_under(now, 200 * MS)
                && e.idr
            {
                break (now, e);
            }
            assert!(now < t + SECOND, "no IDR");
        };
        assert_eq!(idr.1.reason, Reason::Keyframe);
        assert!(
            idr.0 >= t + 300 * MS && idr.0 <= t + 310 * MS,
            "{:?}",
            idr.0 - t
        );
        // Rechecked every 10 ms, not polled in a loop
        assert!(polls <= 33, "{polls} polls");
    }

    #[test]
    fn test_a_request_without_a_reason_waits_at_most_1_s() {
        let mut p = running(SECOND, 1000);
        let t = 3 * SECOND;
        p.request_keyframe();
        // The count starts at the first poll that sees it (the frame at 34 ms): the first
        // frame from 1.034 s
        let (after, _, _) = until_idr(&mut p, t, 60);
        assert_eq!(after, 1054 * MS);
    }
}
