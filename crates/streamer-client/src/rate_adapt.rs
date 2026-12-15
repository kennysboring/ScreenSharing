//! The encoder's target rate from the viewers' link feedback: AIMD on the worst viewer.
//!
//! One encoder feeds every viewer, so the most congested link sets the rate. Per viewer, each
//! sample (about one a second) gives the share of sent packets the browser asked for again
//! (NACK, each sequence number once per second), the RTT and the jitter of a new receiver
//! report, and the report's loss, which only backs the NACK signal up because retransmissions
//! and reordering distort the receiver's count. The RTT is the main delay signal: 100 ms in
//! every clean netem run of 2026-12-15, ~505 ms in A and E2 when they collapsed. A viewer is:
//! - congested: NACKs ask for 5% or more of the packets (over 2 s), or for 2 new reports in a
//!   row the RTT is 150 ms over its baseline, or the jitter is 4 times its baseline and 15 ms
//!   over it *and* the RTT is 50 ms over its baseline or NACKs ask for 2% or more, or the
//!   report loses 10% while NACKs ask for 2% or more, or nothing (no report, no NACK) has come
//!   for 5 s (once per silence: see below);
//! - uncertain: nothing has come for 3 s; the rate cannot climb;
//! - clean: NACKs under 2% and RTT under baseline + 50 ms;
//! - otherwise neither, and the rate holds.
//!
//! The jitter alone never lowers the rate and never stops it climbing: our own pacer's queue
//! raises it (C-heavy, 2026-12-15: 7.8 ms at the start, then 83-172 ms with the RTT at its
//! baseline), and so does an IDR's burst.
//!
//! A delay must last: one IDR's burst through a tight link raises the jitter for one report,
//! and that is our own doing, not congestion. A viewer that went silent cannot be trusted:
//! its link may be the one that broke, or its browser may have stopped (a hung tab, its ICE
//! still answering, so its session stays open). 3 s without a report or a NACK: no climbing;
//! 5 s: one decrease (anchored as any other), and no more for that silence; 10 s: it leaves
//! the calculation ([`SilenceEvent::Ignored`]) until a report or a NACK comes again
//! ([`SilenceEvent::Back`]). One stopped tab can cost the others one step, never the floor.
//!
//! Random loss of about 1% (Wi-Fi, a noisy path) shows as NACKs for about 1% of the packets,
//! with no delay: clean, so it never lowers the rate. The RTT baseline is the minimum over the
//! last 30 s of the RTTs that looked clean (a congested sample would raise the baseline to the
//! congestion and hide it). A path that really changed has no clean sample for 30 s: the
//! window empties and the next sample becomes the new baseline. The jitter baseline is the
//! median over the last 30 s of the jitters of clean reports (RTT clean, NACKs under 2%) from
//! 10 s after the viewer joined: a minimum would keep the start's near-idle value.
//!
//! Congested: the target drops to 0.85 of the lower of itself and the peak rate actually sent
//! (1 s windows over the last 5 s), so a target far above what the screen needs comes down to
//! where the stream is in one step; then nothing changes for 2 s (the feedback lags by an RTT
//! and a report interval). Clean: it climbs by 5% of the ceiling per second, but never above
//! 1.5 times the peak sent over the last 10 s (or 1 Mbit/s if that is higher): a still screen
//! sends little, and a target far above it would only be found to be too high once the screen
//! moves. It starts at 2 Mbit/s (or the ceiling, if lower) and stays between the floor and the
//! ceiling (the `--bitrate`).
//!
//! Application-limited: when the stream sends under half the target (1 s peaks) for 3 s in a
//! row with no viewer congested (a still screen), the target and the climb cap are frozen:
//! nothing climbs, nothing decays, so movement gets the rate it had before. Movement (a second
//! at half the target or more) ends it, and for the next 10 s the cap is at least the frozen
//! one. Congestion ends it too (the decrease applies). A second with an IDR (periodic, PLI or
//! a viewer joining) is left out of the test either way, and out of the climb cap's peak: an
//! IDR alone is not movement, nor what the screen needs. The
//! time application-limited adds up across short exits (under 2 s), and once it reaches 60 s
//! the freeze expires and the target goes to min(target, 2 Mbit/s): the link may have changed
//! since. 2 s or more of movement or congestion starts the count again. A decrease anchors to the
//! peak sent only when that peak is at least half the target; below, it is 0.85 x target
//! (a still screen's low rate says nothing about the link).
//!
//! Pure: time is a `Duration` on the caller's clock; nothing here reads a clock or does I/O.

use std::{collections::HashMap, collections::VecDeque, time::Duration};

/// Lowest target, for the screen at 1080p and 30 fps: a still 1080p screen already costs about
/// 1.3 Mbit/s at 30 fps (KWin delivers identical frames, each P-frame ~5.4 KB whatever the QP,
/// and Mesa forces skip_frame off), so the encoder cannot honour a lower target and the
/// congestion would stay. Going lower needs fewer frames (dedupe, a lower fps) or a smaller
/// picture (a resolution ladder), not a lower number here.
pub const FLOOR_1080P30_BPS: u32 = 1_500_000;
/// The start, unless the ceiling is lower: a guess that fits most links, raised from there.
pub const START_BPS: u32 = 2_000_000;
/// The climb cap (1.5 times the peak sent) is never lower than this (nor than the floor).
pub const MIN_INCREASE_CAP_BPS: u32 = 1_000_000;

/// What the controller reacts to, and how much.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    pub decrease_factor: f64,
    /// No change after a decrease for this long
    pub hold_after_decrease: Duration,
    /// Climb per second on a clean network, as a share of the ceiling
    pub increase_per_second: f64,
    /// NACKed share of sent packets: at or over `nack_congested` congested, under `nack_clean`
    /// clean
    pub nack_congested: f64,
    pub nack_clean: f64,
    /// Window the NACK share is taken over
    pub nack_window: Duration,
    pub rtt_rise_congested: Duration,
    pub rtt_rise_clean: Duration,
    pub rtt_baseline_window: Duration,
    /// Jitter congested at `jitter_factor` times the baseline and `jitter_rise` over it
    pub jitter_factor: f64,
    pub jitter_rise: Duration,
    pub jitter_baseline_window: Duration,
    /// Jitter samples enter the baseline only from this long after the viewer joined
    pub jitter_baseline_after: Duration,
    /// Receiver report loss that counts (with NACKs at `nack_clean` or more)
    pub report_loss_congested: f64,
    /// New reports in a row a delay signal (RTT, jitter) must show before it counts
    pub delay_persistence: u32,
    /// Without a report or a NACK for this long a viewer is uncertain (no climbing)...
    pub silent_uncertain: Duration,
    /// ...for this long, congested once (one decrease per silence)...
    pub silent_congested: Duration,
    /// ...and for this long, left out of the calculation until it is heard again
    pub silent_ignored: Duration,
    /// A decrease goes to `decrease_factor` times the peak sent over this window, if lower
    pub decrease_peak_window: Duration,
    /// The climb stops at `increase_cap_factor` times the peak sent over
    /// `increase_peak_window`
    pub increase_cap_factor: f64,
    pub increase_peak_window: Duration,
    /// Application-limited: a sent peak under this share of the target...
    pub app_limited_share: f64,
    /// ...for this many ticks in a row, with no viewer congested, freezes the target and cap
    pub app_limited_ticks: u32,
    /// The freeze expires after this long application-limited in all (the target goes to
    /// min(target, START_BPS))...
    pub app_limited_expiry: Duration,
    /// ...a count that only starts again after this long not application-limited
    pub app_limited_reset_after: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            decrease_factor: 0.85,
            hold_after_decrease: Duration::from_secs(2),
            increase_per_second: 0.05,
            nack_congested: 0.05,
            nack_clean: 0.02,
            nack_window: Duration::from_secs(2),
            rtt_rise_congested: Duration::from_millis(150),
            rtt_rise_clean: Duration::from_millis(50),
            rtt_baseline_window: Duration::from_secs(30),
            jitter_factor: 4.0,
            jitter_rise: Duration::from_millis(15),
            jitter_baseline_window: Duration::from_secs(30),
            jitter_baseline_after: Duration::from_secs(10),
            report_loss_congested: 0.10,
            delay_persistence: 2,
            silent_uncertain: Duration::from_secs(3),
            silent_congested: Duration::from_secs(5),
            silent_ignored: Duration::from_secs(10),
            decrease_peak_window: Duration::from_secs(5),
            increase_cap_factor: 1.5,
            increase_peak_window: Duration::from_secs(10),
            app_limited_share: 0.5,
            app_limited_ticks: 3,
            app_limited_expiry: Duration::from_secs(60),
            app_limited_reset_after: Duration::from_secs(2),
        }
    }
}

/// One viewer's link over the last interval (about a second).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub at: Duration,
    /// Packets sent in the interval (new ones, not resends)
    pub packets_sent: u64,
    /// Their bytes (RTP payload)
    pub bytes_sent: u64,
    /// Distinct packets the browser's NACKs asked for in the interval
    pub packets_asked: u64,
    /// A receiver report came in the interval: the fields below are its
    pub new_report: bool,
    /// An IDR started leaving in the interval
    pub keyframe: bool,
    /// Bytes of keyframe packets (SPS, PPS, IDR slices) among `bytes_sent`
    pub keyframe_bytes: u64,
    pub rtt: Option<Duration>,
    pub jitter: Option<Duration>,
    /// The report's loss fraction (0..=1)
    pub report_loss: Option<f64>,
}

/// How a viewer's link looks now, from best to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Condition {
    Clean,
    Neither,
    /// Nothing heard for a while: no climbing
    Uncertain,
    Congested,
}

/// Why a viewer is congested (the first signal that says so).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Signal {
    Nacks(f64),
    Rtt {
        now: Duration,
        baseline: Duration,
    },
    Jitter {
        now: Duration,
        baseline: Duration,
    },
    ReportLoss(f64),
    /// No report and no NACK for this long
    Silent(Duration),
}

impl std::fmt::Display for Signal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = |d: &Duration| d.as_secs_f64() * 1000.0;
        match self {
            Signal::Nacks(share) => write!(f, "NACKs for {:.1}% of the packets", share * 100.0),
            Signal::Rtt { now, baseline } => {
                write!(f, "RTT {:.0} ms vs {:.0} ms", ms(now), ms(baseline))
            }
            Signal::Jitter { now, baseline } => {
                write!(f, "jitter {:.1} ms vs {:.1} ms", ms(now), ms(baseline))
            }
            Signal::ReportLoss(loss) => write!(f, "report loss {:.1}%", loss * 100.0),
            Signal::Silent(d) => write!(f, "no feedback for {:.1} s", d.as_secs_f64()),
        }
    }
}

/// A sliding window of `(at, value)` samples: its minimum or its median.
#[derive(Debug, Default, Clone)]
struct Window {
    samples: VecDeque<(Duration, Duration)>,
}

impl Window {
    fn push(&mut self, at: Duration, value: Duration, window: Duration) {
        self.samples.push_back((at, value));
        self.expire(at, window);
    }

    fn min(&self) -> Option<Duration> {
        self.samples.iter().map(|&(_, v)| v).min()
    }

    /// The middle value (the lower of the two middle ones for an even count).
    fn median(&self) -> Option<Duration> {
        let mut values: Vec<Duration> = self.samples.iter().map(|&(_, v)| v).collect();
        values.sort_unstable();
        values.get(values.len().checked_sub(1)? / 2).copied()
    }

    /// Drops what is older than `window` at `now`.
    fn expire(&mut self, now: Duration, window: Duration) {
        while self
            .samples
            .front()
            .is_some_and(|&(t, _)| now.saturating_sub(t) > window)
        {
            self.samples.pop_front();
        }
    }
}

/// Whether the RTT `value` looks clean against the baseline `base` (and so may enter it: a
/// congestion never becomes the baseline).
fn clean_rtt(value: Duration, base: Option<Duration>, tuning: &Tuning) -> bool {
    base.is_none_or(|base| value < base + tuning.rtt_rise_clean)
}

/// One viewer's recent samples and baselines.
#[derive(Debug, Clone)]
struct Viewer {
    recent: VecDeque<Sample>,
    /// When it joined (its first sample): the jitter baseline waits 10 s from then
    joined: Duration,
    rtt_base: Window,
    jitter_base: Window,
    /// New reports in a row with a delay signal, and the latest one
    delay_streak: u32,
    last_delay: Option<Signal>,
    /// The last report or NACK (the first sample counts as one: the viewer just joined)
    last_feedback: Duration,
    /// The latest report's values, for the clean check between reports
    last_rtt: Option<Duration>,
    last_jitter: Option<Duration>,
    last_report_loss: Option<f64>,
    /// This silence already cost its one decrease
    silence_decreased: bool,
    /// Silent long enough to be left out of the calculation; whether that was reported; and
    /// a viewer left out that was heard again, to report
    ignored: bool,
    ignore_reported: bool,
    back_pending: bool,
}

impl Viewer {
    fn new(joined: Duration) -> Self {
        Self {
            recent: VecDeque::new(),
            joined,
            rtt_base: Window::default(),
            jitter_base: Window::default(),
            delay_streak: 0,
            last_delay: None,
            last_feedback: joined,
            last_rtt: None,
            last_jitter: None,
            last_report_loss: None,
            silence_decreased: false,
            ignored: false,
            ignore_reported: false,
            back_pending: false,
        }
    }

    fn observe(&mut self, sample: Sample, tuning: &Tuning) {
        if sample.new_report || sample.packets_asked > 0 {
            self.last_feedback = sample.at;
            self.silence_decreased = false;
            if self.ignored {
                self.ignored = false;
                self.back_pending = self.ignore_reported;
                self.ignore_reported = false;
            }
        }
        self.recent.push_back(sample);
        while self
            .recent
            .front()
            .is_some_and(|s| sample.at.saturating_sub(s.at) >= tuning.nack_window)
        {
            self.recent.pop_front();
        }
        if sample.new_report {
            self.rtt_base.expire(sample.at, tuning.rtt_baseline_window);
            self.jitter_base
                .expire(sample.at, tuning.jitter_baseline_window);
            let rtt_clean = sample
                .rtt
                .is_none_or(|rtt| clean_rtt(rtt, self.rtt_base.min(), tuning));
            // A clean report (RTT clean, NACKs under the clean share) after the first 10 s
            // gives the jitter baseline a sample, whatever its jitter: the jitter alone says
            // nothing about congestion, and the baseline is a median
            let clean_report = rtt_clean && self.nack_share() < tuning.nack_clean;
            if let Some(rtt) = sample.rtt
                && rtt_clean
            {
                self.rtt_base
                    .push(sample.at, rtt, tuning.rtt_baseline_window);
            }
            if let Some(jitter) = sample.jitter
                && clean_report
                && sample.at >= self.joined + tuning.jitter_baseline_after
            {
                self.jitter_base
                    .push(sample.at, jitter, tuning.jitter_baseline_window);
            }
            // Only a new report moves the streak: the same report seen twice is one
            self.last_delay = self.delay_signal(&sample, tuning);
            self.delay_streak = if self.last_delay.is_some() {
                self.delay_streak + 1
            } else {
                0
            };
            self.last_rtt = sample.rtt;
            self.last_jitter = sample.jitter;
            self.last_report_loss = sample.report_loss;
        }
    }

    /// The NACKed share of the packets sent over the window.
    fn nack_share(&self) -> f64 {
        let (asked, sent) = self.recent.iter().fold((0, 0), |(a, s), sample| {
            (a + sample.packets_asked, s + sample.packets_sent)
        });
        if sent == 0 {
            0.0
        } else {
            asked as f64 / sent as f64
        }
    }

    /// Whether `sample` shows a delay rise against the baselines: the RTT 150 ms over its
    /// baseline; or the jitter 4 x its baseline and 15 ms over it, if the RTT is also 50 ms
    /// over its baseline or NACKs ask for the clean share or more (never the jitter alone).
    fn delay_signal(&self, sample: &Sample, tuning: &Tuning) -> Option<Signal> {
        let rtt = sample.rtt.zip(self.rtt_base.min());
        if let Some((now, baseline)) = rtt
            && now >= baseline + tuning.rtt_rise_congested
        {
            return Some(Signal::Rtt { now, baseline });
        }
        let backed = rtt.is_some_and(|(now, baseline)| now >= baseline + tuning.rtt_rise_clean)
            || self.nack_share() >= tuning.nack_clean;
        if let Some((now, baseline)) = sample.jitter.zip(self.jitter_base.median())
            && backed
            && now.as_secs_f64() >= baseline.as_secs_f64() * tuning.jitter_factor
            && now >= baseline + tuning.jitter_rise
        {
            return Some(Signal::Jitter { now, baseline });
        }
        None
    }

    fn condition(&self, now: Duration, tuning: &Tuning) -> (Condition, Option<Signal>) {
        let silent = now.saturating_sub(self.last_feedback);
        // Silent: no climbing; once, a decrease; the last report's signals are stale (acting on
        // them again and again is what took a hung tab's viewers down to the floor)
        if silent > tuning.silent_uncertain {
            if silent >= tuning.silent_congested && !self.silence_decreased {
                return (Condition::Congested, Some(Signal::Silent(silent)));
            }
            return (Condition::Uncertain, None);
        }
        let nacks = self.nack_share();
        if nacks >= tuning.nack_congested {
            return (Condition::Congested, Some(Signal::Nacks(nacks)));
        }
        if self.delay_streak >= tuning.delay_persistence
            && let Some(signal) = self.last_delay
        {
            return (Condition::Congested, Some(signal));
        }
        if let Some(loss) = self.last_report_loss
            && loss >= tuning.report_loss_congested
            && nacks >= tuning.nack_clean
        {
            return (Condition::Congested, Some(Signal::ReportLoss(loss)));
        }

        // Clean on the NACKs and the RTT; the jitter alone never stops a climb
        let rtt = self.last_rtt.zip(self.rtt_base.min());
        match rtt.filter(|&(now, base)| !clean_rtt(now, Some(base), tuning)) {
            _ if nacks >= tuning.nack_clean => (Condition::Neither, Some(Signal::Nacks(nacks))),
            Some((now, baseline)) => (Condition::Neither, Some(Signal::Rtt { now, baseline })),
            None => (Condition::Clean, None),
        }
    }
}

/// What the controller did at a tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    /// Lowered the target, because of this viewer and signal
    Decrease {
        viewer: u32,
        signal: Signal,
    },
    /// Raised the target (every viewer clean)
    Increase,
    /// A decrease was due but the last one is too recent
    Waiting,
    /// A viewer has been silent for a while: no climbing
    Uncertain {
        viewer: u32,
    },
    /// Application-limited: the target and the climb cap are frozen
    Frozen,
    Hold,
}

/// The start and the end of an application-limited freeze.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FreezeEvent {
    /// The stream sends `sent_bps` (1 s peak), under half the target, for 3 s
    Started { sent_bps: f64 },
    /// The stream sends half the target or more again
    Movement,
    /// A viewer is congested (the decrease applies)
    Congestion,
    /// 60 s application-limited in all: the target goes to min(target, 2 Mbit/s)
    Expired,
}

/// A viewer left out of the rate calculation for its silence, or back in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilenceEvent {
    /// No report and no NACK for [`Tuning::silent_ignored`]: left out
    Ignored { viewer: u32 },
    /// Heard again: back in
    Back { viewer: u32 },
}

/// The start and the end of a time congested at the floor: the worst viewer is congested and
/// the target can go no lower (the encoder cannot help any more).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FloorEvent {
    Entered { viewer: u32, signal: Signal },
    Left { after: Duration },
}

/// Why the target did not move at a tick (no decrease, no increase).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HoldReason {
    /// At the ceiling (the `--bitrate`)
    Ceiling,
    /// Every viewer clean, but the climb is capped at `cap_bps`: 1.5 times the peak sent over
    /// the last 10 s without the keyframes' bytes (`peak_bps`; `None` without a rate measured),
    /// never under 1 Mbit/s nor the floor
    ClimbCap { cap_bps: f64, peak_bps: Option<f64> },
    /// The worst viewer is neither congested nor clean, because of this signal: NACKs between
    /// the clean and congested shares, or the RTT 50 ms or more over its baseline
    NotClean { viewer: u32, signal: Signal },
    /// A decrease was due, but the last one was under 2 s ago
    WaitingAfterDecrease,
    /// Clean, but the last decrease was under 2 s ago
    AfterDecrease,
    /// A viewer has been silent for a while
    Silent { viewer: u32 },
    /// Application-limited: the target and the climb cap are frozen
    Frozen,
    /// The tick a freeze expired: the target is where the expiry put it
    Expired,
    /// No viewer
    NoViewers,
}

impl HoldReason {
    /// Which reason, without its values: the log line changes only when this does.
    pub fn kind(&self) -> (u8, u8) {
        let signal = |s: &Signal| match s {
            Signal::Nacks(_) => 0,
            Signal::Rtt { .. } => 1,
            Signal::Jitter { .. } => 2,
            Signal::ReportLoss(_) => 3,
            Signal::Silent(_) => 4,
        };
        match self {
            HoldReason::Ceiling => (0, 0),
            HoldReason::ClimbCap { .. } => (1, 0),
            HoldReason::NotClean { signal: s, .. } => (2, signal(s)),
            HoldReason::WaitingAfterDecrease => (3, 0),
            HoldReason::AfterDecrease => (4, 0),
            HoldReason::Silent { .. } => (5, 0),
            HoldReason::Frozen => (6, 0),
            HoldReason::Expired => (7, 0),
            HoldReason::NoViewers => (8, 0),
        }
    }
}

impl std::fmt::Display for HoldReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kbit = |bps: f64| (bps / 1000.0).round();
        match self {
            HoldReason::Ceiling => write!(f, "at the ceiling"),
            HoldReason::ClimbCap { cap_bps, peak_bps } => match peak_bps {
                Some(peak) => write!(
                    f,
                    "climb cap {} kbit/s (1.5 x the 10 s peak sent without the keyframes' bytes, \
                     {} kbit/s)",
                    kbit(*cap_bps),
                    kbit(*peak)
                ),
                None => write!(
                    f,
                    "climb cap {} kbit/s (no rate measured in the last 10 s)",
                    kbit(*cap_bps)
                ),
            },
            HoldReason::NotClean { viewer, signal } => {
                write!(f, "viewer {viewer} not clean: {signal}")
            }
            HoldReason::WaitingAfterDecrease => {
                write!(f, "congested, but the last decrease was under 2 s ago")
            }
            HoldReason::AfterDecrease => write!(f, "clean, the last decrease under 2 s ago"),
            HoldReason::Silent { viewer } => write!(f, "viewer {viewer} silent"),
            HoldReason::Frozen => write!(f, "application-limited (frozen)"),
            HoldReason::Expired => write!(f, "the application-limited freeze just expired"),
            HoldReason::NoViewers => write!(f, "no viewer"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decision {
    pub target_bps: u32,
    pub action: Action,
    /// Set on the tick a time congested at the floor starts or ends
    pub floor: Option<FloorEvent>,
    /// Set on the tick an application-limited freeze starts or ends
    pub freeze: Option<FreezeEvent>,
    /// Why the target did not move, on a tick it did not
    pub hold: Option<HoldReason>,
    /// A viewer left out for its silence, or back (one per tick; more wait for the next)
    pub silence: Option<SilenceEvent>,
}

/// The target rate of the shared encoder, from every viewer's samples.
#[derive(Debug, Clone)]
pub struct RateController {
    tuning: Tuning,
    floor_bps: f64,
    ceiling_bps: f64,
    target_bps: f64,
    viewers: HashMap<u32, Viewer>,
    /// The rate each sample measured (bits per second), every viewer's, for the peaks: all of
    /// it, and without the keyframes' bytes
    sent: VecDeque<(Duration, f64, f64)>,
    /// Each viewer's previous sample time, to turn bytes into a rate
    last_sample: HashMap<u32, Duration>,
    last_decrease: Option<Duration>,
    last_tick: Option<Duration>,
    /// Since when congested at the floor, and the earlier times added up
    floor_since: Option<Duration>,
    floor_total: Duration,
    /// The highest rate measured since the last tick (one 1 s peak per tick)
    tick_sent: Option<f64>,
    /// A sample since the last tick carried an IDR: the tick is left out of the freeze test
    tick_keyframe: bool,
    /// The encoder skipped frames since the last tick (the sessions' queues were full): the
    /// tick is left out of the freeze test too, the low rate is the link's, not the screen's
    tick_skipped: bool,
    /// Time application-limited so far (across short exits), and since when not
    limited_total: Duration,
    not_limited_since: Option<Duration>,
    /// Ticks in a row whose peak was under `app_limited_share` of the target
    low_ticks: u32,
    /// Frozen, with the climb cap of the last moving stretch
    frozen: Option<f64>,
    /// After a freeze ends with movement: the cap stays at least this until then
    cap_floor: Option<(Duration, f64)>,
    /// The climb cap at the last tick that computed one
    last_cap: f64,
}

impl RateController {
    /// Starts at [`START_BPS`], or the ceiling (the `--bitrate`) if lower.
    pub fn new(floor_bps: u32, ceiling_bps: u32, tuning: Tuning) -> Self {
        let ceiling = f64::from(ceiling_bps.max(floor_bps));
        Self {
            tuning,
            floor_bps: f64::from(floor_bps),
            ceiling_bps: ceiling,
            target_bps: ceiling.min(f64::from(START_BPS)).max(f64::from(floor_bps)),
            viewers: HashMap::new(),
            sent: VecDeque::new(),
            last_sample: HashMap::new(),
            last_decrease: None,
            last_tick: None,
            floor_since: None,
            floor_total: Duration::ZERO,
            tick_sent: None,
            tick_keyframe: false,
            tick_skipped: false,
            limited_total: Duration::ZERO,
            not_limited_since: None,
            low_ticks: 0,
            frozen: None,
            cap_floor: None,
            last_cap: 0.0,
        }
    }

    pub fn target_bps(&self) -> u32 {
        self.target_bps.round() as u32
    }

    /// A new sample of `viewer`'s link; the first one is when the viewer joined.
    pub fn observe(&mut self, viewer: u32, sample: Sample) {
        let tuning = self.tuning;
        if let Some(previous) = self.last_sample.insert(viewer, sample.at) {
            let interval = sample.at.saturating_sub(previous).as_secs_f64();
            if interval > 0.0 {
                let bps = sample.bytes_sent as f64 * 8.0 / interval;
                let without_keyframes =
                    sample.bytes_sent.saturating_sub(sample.keyframe_bytes) as f64 * 8.0 / interval;
                self.sent.push_back((sample.at, bps, without_keyframes));
                self.tick_sent = Some(self.tick_sent.map_or(bps, |peak| peak.max(bps)));
            }
        }
        let keep = tuning.increase_peak_window.max(tuning.decrease_peak_window);
        while self
            .sent
            .front()
            .is_some_and(|&(t, _, _)| sample.at.saturating_sub(t) > keep)
        {
            self.sent.pop_front();
        }
        self.tick_keyframe |= sample.keyframe;
        self.viewers
            .entry(viewer)
            .or_insert_with(|| Viewer::new(sample.at))
            .observe(sample, &tuning);
    }

    /// The encoder skipped frames since the last tick (backpressure).
    pub fn encoder_skipped(&mut self) {
        self.tick_skipped = true;
    }

    /// The viewer's session closed.
    pub fn forget(&mut self, viewer: u32) {
        self.viewers.remove(&viewer);
        self.last_sample.remove(&viewer);
    }

    /// The highest rate measured over the last `window` before `now`, if any; without the
    /// keyframes' bytes when `without_keyframes` (an IDR is not what the screen needs: only the
    /// P frames show that, and a second with an IDR still has them).
    fn peak_sent(&self, now: Duration, window: Duration, without_keyframes: bool) -> Option<f64> {
        self.sent
            .iter()
            .filter(|&&(t, _, _)| now.saturating_sub(t) <= window)
            .map(|&(_, bps, without)| if without_keyframes { without } else { bps })
            .reduce(f64::max)
    }

    /// Decides at `now` from every connected viewer's latest samples.
    pub fn tick(&mut self, now: Duration) -> Decision {
        let elapsed = self
            .last_tick
            .map_or(Duration::ZERO, |last| now.saturating_sub(last))
            .min(Duration::from_secs(1));
        self.last_tick = Some(now);

        let tuning = self.tuning;
        // Viewers silent for too long leave the calculation (until heard again)
        for v in self.viewers.values_mut() {
            if !v.ignored && now.saturating_sub(v.last_feedback) >= tuning.silent_ignored {
                v.ignored = true;
            }
        }
        let silence = self.silence_event();
        let worst = self
            .viewers
            .iter()
            .filter(|(_, v)| !v.ignored)
            .map(|(&id, v)| (id, v.condition(now, &tuning)))
            .max_by_key(|&(id, (condition, _))| (condition, std::cmp::Reverse(id)));

        let holding = self
            .last_decrease
            .is_some_and(|at| now.saturating_sub(at) < tuning.hold_after_decrease);
        let congested = matches!(worst, Some((_, (Condition::Congested, _))));
        let freeze = self.track_freeze(now, elapsed, congested);
        let mut hold = None;
        let action = match worst {
            Some((viewer, (Condition::Congested, Some(signal)))) => {
                if holding {
                    hold = Some(HoldReason::WaitingAfterDecrease);
                    Action::Waiting
                } else {
                    // Anchored to what the stream sends only when that says something about
                    // the link: a still screen's trickle does not
                    let mut lower = self.target_bps * tuning.decrease_factor;
                    if let Some(peak) = self.peak_sent(now, tuning.decrease_peak_window, false)
                        && peak >= self.target_bps * tuning.app_limited_share
                    {
                        lower = lower.min(peak * tuning.decrease_factor);
                    }
                    self.target_bps = lower.max(self.floor_bps);
                    self.last_decrease = Some(now);
                    // Every viewer silent long enough has had its one decrease
                    for v in self.viewers.values_mut() {
                        if now.saturating_sub(v.last_feedback) >= tuning.silent_congested {
                            v.silence_decreased = true;
                        }
                    }
                    Action::Decrease { viewer, signal }
                }
            }
            Some((viewer, (Condition::Uncertain, _))) => {
                hold = Some(HoldReason::Silent { viewer });
                Action::Uncertain { viewer }
            }
            _ if self.frozen.is_some() => {
                hold = Some(HoldReason::Frozen);
                Action::Frozen
            }
            // The tick a freeze expires leaves the target where the expiry put it
            Some((_, (Condition::Clean, _)))
                if !holding && freeze != Some(FreezeEvent::Expired) =>
            {
                let floor_of_cap = self
                    .cap_floor
                    .filter(|&(until, _)| now < until)
                    .map_or(0.0, |(_, cap)| cap);
                let peak = self.peak_sent(now, tuning.increase_peak_window, true);
                let cap = peak
                    .map_or(0.0, |peak| peak * tuning.increase_cap_factor)
                    .max(f64::from(MIN_INCREASE_CAP_BPS))
                    .max(self.floor_bps)
                    .max(floor_of_cap)
                    .min(self.ceiling_bps);
                self.last_cap = cap;
                let step = self.ceiling_bps * tuning.increase_per_second * elapsed.as_secs_f64();
                let raised = (self.target_bps + step).min(cap);
                if raised > self.target_bps {
                    self.target_bps = raised;
                    Action::Increase
                } else {
                    hold = Some(if self.target_bps >= self.ceiling_bps {
                        HoldReason::Ceiling
                    } else {
                        HoldReason::ClimbCap {
                            cap_bps: cap,
                            peak_bps: peak,
                        }
                    });
                    Action::Hold
                }
            }
            Some((_, (Condition::Clean, _))) => {
                hold = Some(if freeze == Some(FreezeEvent::Expired) {
                    HoldReason::Expired
                } else {
                    HoldReason::AfterDecrease
                });
                Action::Hold
            }
            Some((viewer, (Condition::Neither, Some(signal)))) => {
                hold = Some(HoldReason::NotClean { viewer, signal });
                Action::Hold
            }
            None => {
                hold = Some(HoldReason::NoViewers);
                Action::Hold
            }
            _ => Action::Hold,
        };
        let floor = self.track_floor(now, worst);
        Decision {
            target_bps: self.target_bps(),
            action,
            floor,
            freeze,
            hold,
            silence,
        }
    }

    /// The first viewer (by id) left out or back that was not reported yet.
    fn silence_event(&mut self) -> Option<SilenceEvent> {
        let mut ids: Vec<u32> = self.viewers.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let v = self.viewers.get_mut(&id)?;
            if v.ignored && !v.ignore_reported {
                v.ignore_reported = true;
                return Some(SilenceEvent::Ignored { viewer: id });
            }
            if v.back_pending {
                v.back_pending = false;
                return Some(SilenceEvent::Back { viewer: id });
            }
        }
        None
    }

    /// The per-second signals line: the longest wait in the sessions' send queues (the
    /// pacer's, as the encoder's backpressure reads it) and, per viewer, the sample it just
    /// took (packets and bytes sent, the keyframes' share, unique packets NACKed, the new
    /// report's RTT, jitter and loss) with what the controller makes of it (the NACKed share
    /// over its window, the RTT and jitter baselines). `key=value` fields, viewers apart by
    /// ` | `, `-` for no value: the replay reads it back into samples.
    pub fn signals_line(&self, queue_wait: Duration, samples: &[(u32, Sample)]) -> String {
        let ms = |d: Option<Duration>| {
            d.map_or("-".to_owned(), |d| {
                format!("{:.1}", d.as_secs_f64() * 1000.0)
            })
        };
        let mut line = format!("rate: signals: wait_ms={}", ms(Some(queue_wait)));
        for &(id, s) in samples {
            let viewer = self.viewers.get(&id);
            let report = |v: Option<Duration>| ms(v.filter(|_| s.new_report));
            line += &format!(
                " | v={id} sent={} bytes={} kf={} kf_bytes={} asked={} nack_pct={} report={} \
                 rtt_ms={} rtt_base_ms={} jitter_ms={} jitter_base_ms={} loss_pct={}",
                s.packets_sent,
                s.bytes_sent,
                u8::from(s.keyframe),
                s.keyframe_bytes,
                s.packets_asked,
                viewer.map_or("-".to_owned(), |v| format!("{:.2}", v.nack_share() * 100.0)),
                u8::from(s.new_report),
                report(s.rtt),
                ms(viewer.and_then(|v| v.rtt_base.min())),
                report(s.jitter),
                ms(viewer.and_then(|v| v.jitter_base.median())),
                s.report_loss
                    .filter(|_| s.new_report)
                    .map_or("-".to_owned(), |l| format!("{:.2}", l * 100.0)),
            );
        }
        line
    }

    /// Whether the target is frozen (application-limited).
    pub fn is_frozen(&self) -> bool {
        self.frozen.is_some()
    }

    /// Counts the low ticks and the time application-limited, and starts or ends the freeze;
    /// before the action, so a freeze that ends on this tick lets it act. `elapsed` is the
    /// time since the last tick.
    fn track_freeze(
        &mut self,
        now: Duration,
        elapsed: Duration,
        congested: bool,
    ) -> Option<FreezeEvent> {
        let tuning = self.tuning;
        let sent = self.tick_sent.take();
        let keyframe = std::mem::take(&mut self.tick_keyframe);
        let skipped = std::mem::take(&mut self.tick_skipped);
        // A tick is limited (low and no congestion), not limited (movement or congestion), or,
        // with an IDR, frames skipped for the queues, or no sample, neither: it neither counts
        // nor breaks the stretch
        let limited = match sent {
            _ if congested => Some(false),
            Some(_) if keyframe || skipped => None,
            Some(sent) => Some(sent < self.target_bps * tuning.app_limited_share),
            None => None,
        };
        match limited {
            Some(true) => {
                self.low_ticks += 1;
                self.not_limited_since = None;
            }
            Some(false) => {
                self.low_ticks = 0;
                let since = *self.not_limited_since.get_or_insert(now);
                if now.saturating_sub(since) + elapsed >= tuning.app_limited_reset_after {
                    self.limited_total = Duration::ZERO;
                }
            }
            None => {}
        }
        // The stretch's time: limited ticks and the neutral ones inside it
        if self.low_ticks > 0 || (self.frozen.is_some() && limited.is_none()) {
            self.limited_total += elapsed;
        }
        if let Some(cap) = self.frozen {
            if congested {
                self.frozen = None;
                return Some(FreezeEvent::Congestion);
            }
            if self.limited_total >= tuning.app_limited_expiry {
                self.frozen = None;
                self.limited_total = Duration::ZERO;
                self.target_bps = self
                    .target_bps
                    .min(f64::from(START_BPS))
                    .max(self.floor_bps);
                return Some(FreezeEvent::Expired);
            }
            if limited == Some(false) {
                self.frozen = None;
                self.cap_floor = Some((now + tuning.increase_peak_window, cap));
                return Some(FreezeEvent::Movement);
            }
            return None;
        }
        if limited == Some(true) && self.low_ticks >= tuning.app_limited_ticks {
            let sent_bps = sent.unwrap_or(0.0);
            self.frozen = Some(self.last_cap.max(self.target_bps));
            return Some(FreezeEvent::Started { sent_bps });
        }
        None
    }

    /// Time congested at the floor so far, the current stretch included.
    pub fn congested_at_floor(&self, now: Duration) -> Duration {
        self.floor_total
            + self
                .floor_since
                .map_or(Duration::ZERO, |since| now.saturating_sub(since))
    }

    pub fn is_congested_at_floor(&self) -> bool {
        self.floor_since.is_some()
    }

    fn track_floor(
        &mut self,
        now: Duration,
        worst: Option<(u32, (Condition, Option<Signal>))>,
    ) -> Option<FloorEvent> {
        let at_floor = self.target_bps <= self.floor_bps;
        match (worst, self.floor_since) {
            (Some((viewer, (Condition::Congested, Some(signal)))), None) if at_floor => {
                self.floor_since = Some(now);
                Some(FloorEvent::Entered { viewer, signal })
            }
            (Some((_, (Condition::Congested, _))), Some(_)) if at_floor => None,
            (_, Some(since)) => {
                let after = now.saturating_sub(since);
                self.floor_total += after;
                self.floor_since = None;
                Some(FloorEvent::Left { after })
            }
            _ => None,
        }
    }
}

/// A change of the encoder's rate, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct RateChange {
    pub from_bps: u32,
    pub to_bps: u32,
    pub reason: String,
}

impl std::fmt::Display for RateChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "rate: {} → {} kbit/s ({})",
            self.from_bps / 1000,
            self.to_bps / 1000,
            self.reason
        )
    }
}

/// Turns the controller's targets into encoder changes: at most one per [`Self::MIN_INTERVAL`],
/// and only when the target is [`Self::MIN_CHANGE`] away from the rate applied. Each change
/// carries the reason of the last decision that moved the target.
#[derive(Debug, Clone)]
pub struct RateApplier {
    applied_bps: u32,
    last_change: Option<Duration>,
    reason: String,
}

impl RateApplier {
    pub const MIN_INTERVAL: Duration = Duration::from_secs(1);
    pub const MIN_CHANGE: f64 = 0.05;

    /// `applied_bps`: the rate the encoder was opened with.
    pub fn new(applied_bps: u32) -> Self {
        Self {
            applied_bps,
            last_change: None,
            reason: "start".to_owned(),
        }
    }

    /// The change to make after `decision` at `now`, if any.
    pub fn update(&mut self, now: Duration, decision: &Decision) -> Option<RateChange> {
        match decision.action {
            Action::Decrease { viewer, signal } => {
                self.reason = format!("viewer {viewer}: {signal}")
            }
            Action::Increase => self.reason = "the links are clean".to_owned(),
            Action::Waiting | Action::Uncertain { .. } | Action::Frozen | Action::Hold => {}
        }
        if decision.freeze == Some(FreezeEvent::Expired) {
            self.reason = "application-limited for 60 s: back to at most 2 Mbit/s".to_owned();
        }
        let target = decision.target_bps;
        let applied = f64::from(self.applied_bps);
        let far_enough = (f64::from(target) - applied).abs() >= applied * Self::MIN_CHANGE;
        let time = self
            .last_change
            .is_none_or(|last| now.saturating_sub(last) >= Self::MIN_INTERVAL);
        if !(far_enough && time) {
            return None;
        }
        let change = RateChange {
            from_bps: self.applied_bps,
            to_bps: target,
            reason: self.reason.clone(),
        };
        self.applied_bps = target;
        self.last_change = Some(now);
        Some(change)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);
    const MS: Duration = Duration::from_millis(1);

    fn controller() -> RateController {
        RateController::new(FLOOR_1080P30_BPS, 4_000_000, Tuning::default())
    }

    /// A clean second with a new report: 250 packets of 1 200 bytes (2.4 Mbit/s), `asked` of
    /// them NACKed, 100 ms RTT, 5 ms jitter.
    fn sample(asked: u64) -> Sample {
        Sample {
            at: Duration::ZERO,
            packets_sent: 250,
            bytes_sent: 250 * 1_200,
            packets_asked: asked,
            new_report: true,
            keyframe: false,
            keyframe_bytes: 0,
            rtt: Some(100 * MS),
            jitter: Some(5 * MS),
            report_loss: Some(asked as f64 / 250.0),
        }
    }

    /// A second at `bps`, clean.
    fn at_rate(bps: u64) -> Sample {
        Sample {
            packets_sent: bps / 8 / 1_200,
            bytes_sent: bps / 8,
            ..sample(0)
        }
    }

    /// Feeds viewer 1 `samples` one second apart from `start`, ticking after each.
    fn run(
        c: &mut RateController,
        start: u32,
        samples: impl IntoIterator<Item = Sample>,
    ) -> Vec<Decision> {
        samples
            .into_iter()
            .enumerate()
            .map(|(i, mut s)| {
                s.at = S * (start + i as u32);
                c.observe(1, s);
                c.tick(s.at)
            })
            .collect()
    }

    /// A controller already at the ceiling, with a sent rate that does not cap it.
    fn at_ceiling() -> RateController {
        let mut c = controller();
        c.target_bps = 4_000_000.0;
        c
    }

    #[test]
    fn test_starts_at_2_mbit_or_the_ceiling() {
        assert_eq!(controller().target_bps(), START_BPS);
        let low = RateController::new(FLOOR_1080P30_BPS, 1_800_000, Tuning::default());
        assert_eq!(low.target_bps(), 1_800_000);
        // A ceiling under the floor: the floor wins
        let under = RateController::new(FLOOR_1080P30_BPS, 1_000_000, Tuning::default());
        assert_eq!(under.target_bps(), FLOOR_1080P30_BPS);
    }

    #[test]
    fn test_random_one_percent_loss_never_lowers_the_rate() {
        let mut c = at_ceiling();
        // ~1% of the packets NACKed, sometimes 2 in a second, no delay change
        let d = run(&mut c, 0, (0..120).map(|i| sample([2, 3, 2, 4, 3][i % 5])));
        assert!(
            !d.iter()
                .any(|d| matches!(d.action, Action::Decrease { .. }))
        );
        assert_eq!(d.last().unwrap().target_bps, 4_000_000);
    }

    #[test]
    fn test_nacks_lower_by_15_percent_of_the_lower_of_target_and_sent_peak_then_wait() {
        let mut c = at_ceiling();
        run(&mut c, 0, (0..5).map(|_| at_rate(3_000_000)));
        // 40 of 250 packets: 7% over the 2 s window with the 312 of the second before
        let d = run(&mut c, 5, (0..4).map(|_| sample(40)));
        // The sent peak over 5 s is 3 Mbit/s, under the 4 Mbit/s target: 0.85 x 3
        assert!(matches!(
            d[0].action,
            Action::Decrease {
                viewer: 1,
                signal: Signal::Nacks(_)
            }
        ));
        assert_eq!(d[0].target_bps, 2_550_000);
        // 1 s later still congested: waits
        assert_eq!(d[1].action, Action::Waiting);
        // 2 s after the decrease: the next one, from the target now (the peak is still 3)
        assert_eq!(d[2].target_bps, 2_167_500);
    }

    #[test]
    fn test_rtt_and_jitter_rises_need_two_new_reports() {
        let mut c = at_ceiling();
        run(&mut c, 0, (0..10).map(|_| sample(0)));
        let mut late = sample(0);
        late.rtt = Some(260 * MS);
        // The same report seen again (no new one) does not count twice
        let repeated = Sample {
            new_report: false,
            ..late
        };
        let d = run(&mut c, 10, [late, repeated, late]);
        assert_eq!(d[0].action, Action::Hold, "one report is not enough");
        assert_eq!(d[1].action, Action::Hold, "no new report");
        assert!(matches!(
            d[2].action,
            Action::Decrease {
                signal: Signal::Rtt { .. },
                ..
            }
        ));

        // The jitter needs the RTT 50 ms over its baseline (or NACKs at 2%) beside it, for two
        // new reports too. 15 clean seconds first: the jitter baseline (5 ms) starts at 10 s
        let mut c = at_ceiling();
        run(&mut c, 0, (0..15).map(|_| sample(0)));
        let mut jittery = sample(0);
        jittery.jitter = Some(25 * MS);
        let d = run(&mut c, 15, [jittery, jittery, jittery]);
        assert!(
            d.iter().all(|d| d.action == Action::Hold),
            "the jitter alone: {d:?}"
        );
        let backed = Sample {
            rtt: Some(160 * MS),
            ..jittery
        };
        let d = run(&mut c, 18, [backed, backed]);
        assert_eq!(d[0].action, Action::Hold, "one report is not enough");
        assert!(matches!(
            d[1].action,
            Action::Decrease {
                signal: Signal::Jitter { .. },
                ..
            }
        ));
    }

    #[test]
    fn test_jitter_backed_by_nacks_at_the_clean_share_is_congestion() {
        let mut c = at_ceiling();
        run(&mut c, 0, (0..15).map(|_| sample(0)));
        // 12 of 250 packets NACKed: 2.4% over the 2 s window, under the congested 5%
        let jittery = Sample {
            jitter: Some(25 * MS),
            ..sample(12)
        };
        let d = run(&mut c, 15, [jittery, jittery]);
        assert!(matches!(
            d[1].action,
            Action::Decrease {
                signal: Signal::Jitter { .. },
                ..
            }
        ));
    }

    #[test]
    fn test_the_jitter_baseline_is_the_median_of_clean_reports_after_10_s() {
        let mut c = controller();
        // 2 ms for the first 10 s (left out), then 40, 50, ... 130 ms, clean on the RTT and NACKs
        let samples = (0..20u64).map(|i| Sample {
            jitter: Some(if i < 10 {
                2 * MS
            } else {
                MS * (40 + 10 * (i as u32 - 10))
            }),
            ..at_rate(3_000_000)
        });
        run(&mut c, 0, samples);
        let base = c.viewers[&1].jitter_base.median();
        // 40..=130: ten values, the lower middle one is 80
        assert_eq!(base, Some(80 * MS));
        // A report with the RTT up does not enter it
        let mut late = at_rate(3_000_000);
        late.rtt = Some(200 * MS);
        late.jitter = Some(500 * MS);
        run(&mut c, 20, [late]);
        assert_eq!(c.viewers[&1].jitter_base.samples.len(), 10);
        // Nor before 10 s: a viewer that just joined has no jitter baseline
        let mut fresh = controller();
        run(&mut fresh, 0, (0..10).map(|_| at_rate(3_000_000)));
        assert_eq!(fresh.viewers[&1].jitter_base.median(), None);
    }

    #[test]
    fn test_one_second_jitter_spikes_from_idr_bursts_are_not_congestion() {
        // A spike every 3 s (a requested IDR through a tight link), clean in between
        let mut c = at_ceiling();
        let mut spike = sample(0);
        spike.jitter = Some(20 * MS);
        let d = run(
            &mut c,
            0,
            (0..60).map(|i| if i % 3 == 2 { spike } else { sample(0) }),
        );
        assert!(
            !d.iter()
                .any(|d| matches!(d.action, Action::Decrease { .. }))
        );
    }

    #[test]
    fn test_a_small_jitter_rise_is_not_congestion() {
        // 4x but only 9 ms over a 3 ms baseline: noise, not a queue
        let mut c = at_ceiling();
        let mut quiet = sample(0);
        quiet.jitter = Some(3 * MS);
        run(&mut c, 0, (0..10).map(|_| quiet));
        let mut noisy = quiet;
        noisy.jitter = Some(12 * MS);
        let d = run(&mut c, 10, [noisy, noisy]);
        assert!(
            !d.iter()
                .any(|d| matches!(d.action, Action::Decrease { .. }))
        );
    }

    #[test]
    fn test_report_loss_counts_only_with_nacks() {
        let mut c = at_ceiling();
        let mut lossy = sample(0);
        // The receiver says 20% but asked for nothing again: distorted count, not acted on
        lossy.report_loss = Some(0.2);
        let d = run(&mut c, 0, [lossy]);
        assert!(!matches!(d[0].action, Action::Decrease { .. }));
        // With NACKs for 2.4% over the 2 s window (under their own 5%), the report backs them up
        let mut backed = sample(12);
        backed.report_loss = Some(0.2);
        let d = run(&mut c, 1, [backed]);
        assert!(matches!(
            d[0].action,
            Action::Decrease {
                signal: Signal::ReportLoss(_),
                ..
            }
        ));
    }

    #[test]
    fn test_a_long_congestion_does_not_become_the_baseline() {
        let mut c = at_ceiling();
        run(&mut c, 0, (0..15).map(|_| sample(0)));
        // 25 s of 25 ms jitter with the RTT 70 ms up: still congestion at the end (a decrease,
        // or the wait after one): those reports are not clean, so neither baseline takes them
        let mut jittery = sample(0);
        jittery.jitter = Some(25 * MS);
        jittery.rtt = Some(170 * MS);
        let d = run(&mut c, 15, (0..25).map(|_| jittery));
        assert!(matches!(
            d[24].action,
            Action::Decrease { .. } | Action::Waiting
        ));
    }

    #[test]
    fn test_a_path_that_changed_for_good_becomes_the_new_baseline() {
        let mut c = at_ceiling();
        run(&mut c, 0, (0..10).map(|_| sample(0)));
        // The RTT goes from 100 to 300 ms and stays: congestion at first, then, once 30 s
        // pass without a clean report, the new normal
        let mut far = sample(0);
        far.rtt = Some(300 * MS);
        let d = run(&mut c, 10, (0..45).map(|_| far));
        assert!(matches!(
            d[1].action,
            Action::Decrease {
                signal: Signal::Rtt { .. },
                ..
            }
        ));
        // Accepted: it climbs again, up to the cap (1.5 x the 2.4 Mbit/s sent)
        assert!(d[30..].iter().any(|d| d.action == Action::Increase));
        assert_eq!(d[44].target_bps, 3_600_000);
    }

    #[test]
    fn test_climbs_5_percent_of_the_ceiling_per_second_to_the_ceiling() {
        let mut c = controller();
        // Sending 3 Mbit/s: the cap (4.5) is over the ceiling
        let d = run(&mut c, 0, (0..20).map(|_| at_rate(3_000_000)));
        // The first tick has no elapsed time; then +200 kbit/s per second from 2 Mbit/s
        assert_eq!(d[0].target_bps, 2_000_000);
        assert_eq!(d[1].target_bps, 2_200_000);
        assert_eq!(d[19].target_bps, 4_000_000, "capped at the ceiling");
    }

    #[test]
    fn test_no_climb_during_the_wait_after_a_decrease() {
        let mut c = at_ceiling();
        let d = run(&mut c, 0, [sample(30), sample(0)]);
        assert!(matches!(d[0].action, Action::Decrease { .. }));
        assert_ne!(d[1].action, Action::Increase);
        assert_eq!(d[1].target_bps, d[0].target_bps);
    }

    #[test]
    fn test_never_below_the_floor() {
        let mut c = at_ceiling();
        let d = run(&mut c, 0, (0..60).map(|_| sample(50)));
        assert_eq!(d.last().unwrap().target_bps, FLOOR_1080P30_BPS);
    }

    #[test]
    fn test_congested_at_the_floor_is_reported_once_each_way() {
        let mut c = at_ceiling();
        // Heavy NACKs: down to the floor in a few decreases, and it stays congested
        let d = run(&mut c, 0, (0..12).map(|_| sample(50)));
        let entered: Vec<usize> = d
            .iter()
            .enumerate()
            .filter(|(_, d)| matches!(d.floor, Some(FloorEvent::Entered { .. })))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(entered.len(), 1, "{d:?}");
        let first = entered[0];
        assert_eq!(d[first].target_bps, FLOOR_1080P30_BPS);
        assert!(c.is_congested_at_floor());
        // Clean again: one Left, with the time spent
        let d = run(&mut c, 12, (0..4).map(|_| sample(0)));
        let left: Vec<_> = d.iter().filter_map(|d| d.floor).collect();
        assert_eq!(left.len(), 1);
        let FloorEvent::Left { after } = left[0] else {
            panic!("{left:?}");
        };
        // The NACK window still holds the last bad second at t=12, so it leaves at t=13
        assert_eq!(after, S * (13 - first as u32));
        assert_eq!(c.congested_at_floor(S * 20), after);
        assert!(!c.is_congested_at_floor());
    }

    #[test]
    fn test_the_climb_cap_is_never_under_the_floor() {
        // A still screen sending 600 kbit/s: 1.5 x 600 k is 900 k, under the floor
        let mut c = RateController::new(FLOOR_1080P30_BPS, 4_000_000, Tuning::default());
        c.target_bps = f64::from(FLOOR_1080P30_BPS);
        let d = run(&mut c, 0, (0..5).map(|_| at_rate(600_000)));
        assert!(d.iter().all(|d| d.target_bps == FLOOR_1080P30_BPS));
    }

    /// A second the session still sends (its ICE alive) and hears nothing back: no report, no
    /// NACK, as from a hung tab.
    fn unheard() -> Sample {
        Sample {
            new_report: false,
            ..at_rate(3_000_000)
        }
    }

    fn silent_decreases(d: &[Decision]) -> usize {
        d.iter()
            .filter(|d| {
                matches!(
                    d.action,
                    Action::Decrease {
                        signal: Signal::Silent(_),
                        ..
                    }
                )
            })
            .count()
    }

    #[test]
    fn test_a_hung_tab_costs_one_decrease_then_leaves_the_calculation() {
        let mut c = controller();
        let d = run(&mut c, 0, (0..3).map(|_| at_rate(3_000_000)));
        let before = d[2].target_bps;
        // Heard last at t=2; from t=3 only unheard seconds, for 60 s
        let d = run(&mut c, 3, (0..60).map(|_| unheard()));
        // Up to 3 s it may climb, then (over 3 s) uncertain: no climbing
        assert!(d.iter().take(3).all(|d| d.target_bps >= before));
        assert_eq!(d[3].action, Action::Uncertain { viewer: 1 }, "t=6: 4 s");
        // 5 s silent (t=7): one decrease, x0.85, and no other
        assert!(matches!(
            d[4].action,
            Action::Decrease {
                signal: Signal::Silent(_),
                ..
            }
        ));
        assert_eq!(silent_decreases(&d), 1);
        assert_eq!(
            d.iter()
                .filter(|d| matches!(d.action, Action::Decrease { .. }))
                .count(),
            1
        );
        // x0.85 of where it was (anchored as any decrease: the peak sent is lower still)
        let after = d[4].target_bps;
        let peak = d[3].target_bps;
        assert!(
            after < peak && after > FLOOR_1080P30_BPS,
            "{peak} -> {after}"
        );
        assert!(
            f64::from(after) >= f64::from(peak) * 0.84,
            "{peak} -> {after}"
        );
        assert!(d.iter().all(|d| d.target_bps >= after), "never lower");
        // 10 s silent (t=12): left out, said once; with no one else, the target holds
        let events: Vec<_> = d.iter().filter_map(|d| d.silence).collect();
        assert_eq!(events, [SilenceEvent::Ignored { viewer: 1 }]);
        assert_eq!(d[9].silence, Some(SilenceEvent::Ignored { viewer: 1 }));
        assert_eq!(d[59].hold, Some(HoldReason::NoViewers));
        assert_eq!(d[59].target_bps, after);
    }

    #[test]
    fn test_a_silent_viewer_heard_again_is_back_in_the_calculation() {
        let mut c = controller();
        run(&mut c, 0, (0..3).map(|_| at_rate(3_000_000)));
        run(&mut c, 3, (0..15).map(|_| unheard()));
        // A report again: back, and clean, so the climb goes on
        let d = run(&mut c, 18, (0..4).map(|_| at_rate(3_000_000)));
        assert_eq!(d[0].silence, Some(SilenceEvent::Back { viewer: 1 }));
        assert!(d.iter().skip(1).all(|d| d.silence.is_none()));
        assert!(d.iter().any(|d| d.action == Action::Increase), "{d:?}");
        // And a new silence costs its one decrease again
        let d = run(&mut c, 22, (0..8).map(|_| unheard()));
        assert_eq!(silent_decreases(&d), 1);
    }

    #[test]
    fn test_a_silence_during_a_real_collapse_still_decreases_once() {
        let mut c = at_ceiling();
        // NACKs for 20% for 6 s: decreases (x0.85, 2 s apart)
        let d = run(&mut c, 0, (0..6).map(|_| sample(50)));
        let collapse = d
            .iter()
            .filter(|d| matches!(d.action, Action::Decrease { .. }))
            .count();
        assert!(collapse >= 2, "{d:?}");
        let before_silence = d[5].target_bps;
        // Then nothing heard for 20 s. The last NACKs stay in their 2 s window for a tick and
        // may cost one more step; the silence itself costs one (at 5 s), and nothing after it
        let d = run(&mut c, 6, (0..20).map(|_| unheard()));
        assert_eq!(silent_decreases(&d), 1, "{d:?}");
        let silent_at = d
            .iter()
            .position(|d| {
                matches!(
                    d.action,
                    Action::Decrease {
                        signal: Signal::Silent(_),
                        ..
                    }
                )
            })
            .expect("the silence's decrease");
        assert_eq!(silent_at, 4, "t=10: 5 s after the last NACKs at t=5");
        assert!(
            !d[silent_at + 1..]
                .iter()
                .any(|d| matches!(d.action, Action::Decrease { .. }))
        );
        let last = d.last().expect("decisions").target_bps;
        assert!(last < before_silence && last as f64 >= before_silence as f64 * 0.85 * 0.84);
    }

    #[test]
    fn test_one_hung_tab_does_not_hold_the_other_viewers_down() {
        let mut c = controller();
        // Viewer 2 clean all along; viewer 1 heard for 3 s, then hung
        let mut decisions = Vec::new();
        for t in 0..40u32 {
            let mut good = at_rate(3_000_000);
            good.at = S * t;
            c.observe(2, good);
            let mut hung = if t < 3 { at_rate(3_000_000) } else { unheard() };
            hung.at = S * t;
            c.observe(1, hung);
            decisions.push(c.tick(S * t));
        }
        let decreases = decisions
            .iter()
            .filter(|d| matches!(d.action, Action::Decrease { .. }))
            .count();
        assert_eq!(decreases, 1, "one step for the silence");
        // Left out at 10 s of silence, the climb goes on for viewer 2: up to the cap
        // (1.5 x 3 Mbit/s, the ceiling)
        assert!(decisions[12..].iter().any(|d| d.action == Action::Increase));
        assert_eq!(decisions[39].target_bps, 4_000_000);
    }

    #[test]
    fn test_nacks_alone_are_feedback_too() {
        // No reports, but NACKs for 1%: the viewer is heard, not silent
        let mut c = at_ceiling();
        let quiet_nacks = Sample {
            new_report: false,
            ..sample(2)
        };
        let d = run(&mut c, 0, (0..10).map(|_| quiet_nacks));
        assert!(
            !d.iter()
                .any(|d| matches!(d.action, Action::Decrease { .. } | Action::Uncertain { .. }))
        );
    }

    #[test]
    fn test_the_worst_viewer_decides() {
        let mut c = at_ceiling();
        for t in 0..5 {
            c.observe(
                1,
                Sample {
                    at: S * t,
                    ..sample(0)
                },
            );
            c.observe(
                2,
                Sample {
                    at: S * t,
                    ..sample(40)
                },
            );
            c.tick(S * t);
        }
        assert!(c.target_bps() < 4_000_000, "viewer 2 pulls it down");
        c.forget(2);
        let mut last = c.tick(S * 5);
        for t in 5..15 {
            c.observe(
                1,
                Sample {
                    at: S * t,
                    ..sample(0)
                },
            );
            last = c.tick(S * t);
        }
        assert_eq!(last.action, Action::Increase, "viewer 1 alone is clean");
    }

    /// A still second: 1.3 Mbit/s (KWin's identical frames), `asked` packets NACKed.
    fn still(asked: u64) -> Sample {
        Sample {
            packets_asked: asked,
            ..at_rate(1_300_000)
        }
    }

    /// At the ceiling after 5 s of a moving screen sending 3 Mbit/s.
    fn moving_at_ceiling() -> RateController {
        let mut c = at_ceiling();
        run(&mut c, 0, (0..5).map(|_| at_rate(3_000_000)));
        assert_eq!(c.target_bps(), 4_000_000);
        c
    }

    #[test]
    fn test_a_still_screen_freezes_and_movement_gets_the_rate_back_at_once() {
        let mut c = moving_at_ceiling();
        let d = run(&mut c, 5, (0..20).map(|_| still(0)));
        // Three low seconds (1.3 < 2 Mbit/s, half the target), then frozen
        assert_eq!(
            d[2].freeze,
            Some(FreezeEvent::Started {
                sent_bps: 1_300_000.0
            })
        );
        assert!(c.is_frozen());
        assert!(d[3..].iter().all(|d| d.action == Action::Frozen));
        assert!(
            d.iter().all(|d| d.target_bps == 4_000_000),
            "nothing decays"
        );
        // Movement again, with no signal: the freeze ends and the rate is there at once
        let d = run(&mut c, 25, (0..5).map(|_| at_rate(3_000_000)));
        assert_eq!(d[0].freeze, Some(FreezeEvent::Movement));
        assert!(!c.is_frozen());
        assert!(d.iter().all(|d| d.target_bps == 4_000_000));
    }

    #[test]
    fn test_congestion_during_a_still_screen_lowers_from_the_target_not_the_trickle() {
        let mut c = moving_at_ceiling();
        run(&mut c, 5, (0..10).map(|_| still(0)));
        assert!(c.is_frozen());
        // 10% NACKed while still: congestion ends the freeze, and the decrease is 0.85 of the
        // target (the 1.3 Mbit/s sent is under half of it, so it is not the anchor; it would
        // have given 1.1, the 1.5 Mbit/s floor)
        // One bad second (the 2 s NACK window keeps it one more tick, inside the 2 s wait)
        let d = run(&mut c, 15, [still(14)]);
        assert_eq!(d[0].freeze, Some(FreezeEvent::Congestion));
        assert!(matches!(d[0].action, Action::Decrease { .. }));
        assert_eq!(d[0].target_bps, 3_400_000);
        // Clean and still again: frozen at 3.4; then movement climbs back to 4 in 3 s
        run(&mut c, 16, (0..7).map(|_| still(0)));
        assert!(c.is_frozen());
        assert_eq!(c.target_bps(), 3_400_000);
        let d = run(&mut c, 23, (0..5).map(|_| at_rate(3_000_000)));
        let back = d.iter().position(|d| d.target_bps == 4_000_000);
        // The first moving second already climbs: 3.6, 3.8, 4.0 (the third second)
        assert_eq!(back, Some(2), "{d:?}");
    }

    #[test]
    fn test_a_freeze_expires_after_60_s_to_at_most_2_mbit() {
        let mut c = moving_at_ceiling();
        let d = run(&mut c, 5, (0..70).map(|_| still(0)));
        let started = d
            .iter()
            .position(|d| matches!(d.freeze, Some(FreezeEvent::Started { .. })))
            .expect("frozen");
        let expired = d
            .iter()
            .position(|d| d.freeze == Some(FreezeEvent::Expired))
            .expect("expired");
        // 60 s application-limited in all, from the first still second (index 0): the 3 s
        // before the freeze count too
        assert_eq!(expired, 59);
        assert_eq!(expired - started, 57);
        assert_eq!(d[expired].target_bps, START_BPS);
        assert!(!c.is_frozen());
        // The applier says why it lowers the encoder's rate
        let mut a = RateApplier::new(4_000_000);
        a.update(S, &decision(4_000_000, Action::Hold));
        let change = a.update(S * 2, &d[expired]).expect("a change to 2 Mbit/s");
        assert!(change.reason.starts_with("application-limited"), "{change}");
    }

    /// A still second with a periodic IDR: 2.5 Mbit/s, over half the 4 Mbit/s target.
    /// A still screen's second with a periodic IDR: 1.3 Mbit/s of P frames and a 150 KB IDR.
    fn still_with_idr() -> Sample {
        Sample {
            keyframe: true,
            keyframe_bytes: 150_000,
            ..at_rate(2_500_000)
        }
    }

    #[test]
    fn test_seconds_with_skipped_frames_are_neutral_for_the_freeze() {
        // The encoder skipping frames (the queues full): the rate falls under half the target
        // because of the link, not the screen. Those ticks neither freeze nor end a freeze
        let mut skipping = moving_at_ceiling();
        let d: Vec<Decision> = (0..6)
            .map(|i| {
                let mut s = still(0);
                s.at = S * (5 + i);
                skipping.observe(1, s);
                skipping.encoder_skipped();
                skipping.tick(s.at)
            })
            .collect();
        assert!(d.iter().all(|d| d.freeze.is_none()), "{d:?}");
        assert!(!skipping.is_frozen());
        // The same seconds without skips: frozen after 3
        let mut still_screen = moving_at_ceiling();
        let d = run(&mut still_screen, 5, (0..6).map(|_| still(0)));
        assert!(matches!(d[2].freeze, Some(FreezeEvent::Started { .. })));
        // Frozen, a skipping second does not end it either
        let mut s = still(0);
        s.at = S * 11;
        still_screen.observe(
            1,
            Sample {
                ..at_rate(3_000_000)
            },
        );
        still_screen.observe(1, s);
        still_screen.encoder_skipped();
        assert!(still_screen.tick(s.at).freeze.is_none());
        assert!(still_screen.is_frozen());
    }

    #[test]
    fn test_a_periodic_idr_on_a_still_screen_does_not_flip_the_freeze() {
        let mut c = moving_at_ceiling();
        // An IDR every 4 s: before, its second ended the freeze as "movement" every time
        let d = run(
            &mut c,
            5,
            (0..70).map(|i| {
                if i % 4 == 3 {
                    still_with_idr()
                } else {
                    still(0)
                }
            }),
        );
        // One freeze, never ended by an IDR, until it expires
        let events: Vec<_> = d.iter().filter_map(|d| d.freeze).collect();
        assert!(
            matches!(
                events[..],
                [FreezeEvent::Started { .. }, FreezeEvent::Expired]
            ),
            "{events:?}"
        );
        assert!(!events.contains(&FreezeEvent::Movement), "{events:?}");
        // 60 s from the first still second, the IDR seconds included
        let expired = d
            .iter()
            .position(|d| d.freeze == Some(FreezeEvent::Expired))
            .expect("expired");
        assert_eq!(expired, 59);
        assert_eq!(d[expired].target_bps, START_BPS);
    }

    #[test]
    fn test_an_idr_every_second_leaves_the_climb_cap_at_1_5_times_the_p_frames() {
        // The drop -> IDR cycle of 2026-11-15: an IDR in every second. Leaving those seconds
        // out left no peak and the cap at the floor; leaving out only the IDR's bytes keeps the
        // P frames: 2 Mbit/s of them, a 150 KB IDR on top, the cap at 3 Mbit/s
        let mut c = controller();
        let d = run(
            &mut c,
            0,
            (0..20).map(|_| Sample {
                keyframe: true,
                keyframe_bytes: 150_000,
                ..at_rate(2_000_000 + 150_000 * 8)
            }),
        );
        let held = d.last().expect("decisions");
        assert_eq!(held.target_bps, 3_000_000);
        match held.hold {
            Some(HoldReason::ClimbCap { cap_bps, peak_bps }) => {
                assert!((cap_bps - 3_000_000.0).abs() < 1.0, "{cap_bps}");
                assert!((peak_bps.unwrap_or(0.0) - 2_000_000.0).abs() < 1.0);
            }
            other => panic!("{other:?}"),
        }
        // It climbed there from the 2 Mbit/s start: +200 kbit/s a second
        assert_eq!(d[1].action, Action::Increase);
    }

    #[test]
    fn test_after_the_expiry_idr_seconds_do_not_lift_the_climb_cap() {
        // Before, the climb cap counted the IDR seconds (1.5 x 2.5 Mbit/s): after the expiry
        // the target climbed from 2 Mbit/s until the still screen was under half of it, and
        // froze again, in a slow cycle
        let mut c = moving_at_ceiling();
        let d = run(
            &mut c,
            5,
            (0..130).map(|i| {
                if i % 4 == 3 {
                    still_with_idr()
                } else {
                    still(0)
                }
            }),
        );
        let expired = d
            .iter()
            .position(|d| d.freeze == Some(FreezeEvent::Expired))
            .expect("expired");
        assert_eq!(expired, 59);
        // From the expiry on: 2 Mbit/s, no climb (the cap is 1.5 x 1.3 Mbit/s, under it), no
        // new freeze (1.3 Mbit/s is over half of 2)
        assert!(
            d[expired..].iter().all(|d| d.target_bps == START_BPS),
            "{:?}",
            &d[expired..]
        );
        assert!(d[expired + 1..].iter().all(|d| d.freeze.is_none()));
    }

    #[test]
    fn test_movement_still_ends_the_freeze_even_starting_with_an_idr() {
        let mut c = moving_at_ceiling();
        run(&mut c, 5, (0..6).map(|_| still(0)));
        assert!(c.is_frozen());
        // The first moving second carries an IDR (a PLI, say): left out; the next one ends it
        let moving_idr = Sample {
            keyframe: true,
            ..at_rate(3_000_000)
        };
        let d = run(&mut c, 11, [moving_idr, at_rate(3_000_000)]);
        assert_eq!(d[0].freeze, None);
        assert!(d[0].action == Action::Frozen);
        assert_eq!(d[1].freeze, Some(FreezeEvent::Movement));
    }

    #[test]
    fn test_short_exits_do_not_restart_the_60_s_long_ones_do() {
        // 30 still seconds, 1 moving, then still: the time adds up, the expiry comes after
        // 60 still seconds in all (61 s from the start)
        let mut c = moving_at_ceiling();
        let d = run(
            &mut c,
            5,
            (0..80).map(|i| {
                if i == 30 {
                    at_rate(3_000_000)
                } else {
                    still(0)
                }
            }),
        );
        let expired = d
            .iter()
            .position(|d| d.freeze == Some(FreezeEvent::Expired))
            .expect("expired");
        assert_eq!(expired, 60);
        // 3 moving seconds in the middle: the count starts again after them
        let mut c = moving_at_ceiling();
        let d = run(
            &mut c,
            5,
            (0..100).map(|i| {
                if (30..33).contains(&i) {
                    at_rate(3_000_000)
                } else {
                    still(0)
                }
            }),
        );
        let expired = d
            .iter()
            .position(|d| d.freeze == Some(FreezeEvent::Expired))
            .expect("expired");
        assert_eq!(
            expired, 92,
            "60 s from the still second after the movement (33)"
        );
    }

    #[test]
    fn test_a_low_rate_without_the_three_seconds_does_not_freeze() {
        let mut c = moving_at_ceiling();
        // Still, moving, still, moving: never three low seconds in a row
        let d = run(
            &mut c,
            5,
            (0..12).map(|i| {
                if i % 3 == 2 {
                    at_rate(3_000_000)
                } else {
                    still(0)
                }
            }),
        );
        assert!(d.iter().all(|d| d.freeze.is_none()), "{d:?}");
    }

    /// A still screen (1.3 Mbit/s: KWin's identical frames still cost ~5.4 KB each at 30 fps)
    /// for 15 s, then a moving one that would take the whole 4 Mbit/s. The encoder sends what
    /// the screen needs, up to the target.
    #[test]
    fn test_still_then_moving_screen() {
        let mut c = controller();
        let mut targets = Vec::new();
        for t in 0..40u32 {
            let demand: u64 = if t < 15 { 1_300_000 } else { 4_000_000 };
            let sent = demand.min(u64::from(c.target_bps()));
            let mut s = at_rate(sent);
            s.at = S * t;
            c.observe(1, s);
            targets.push(c.tick(S * t).target_bps);
        }
        // Still: the target stays at its 2 Mbit/s start (the cap, 1.95, is under it)
        assert!(targets[..15].iter().all(|&t| t == 2_000_000), "{targets:?}");
        // Moving: the stream fills the target and the cap follows it up; +200 kbit/s per
        // second, so the ceiling is 10 s after the movement starts
        assert_eq!(targets[14], 2_000_000);
        assert_eq!(
            targets[15], 2_200_000,
            "the first moving second already lifts the cap"
        );
        let at_ceiling = targets.iter().position(|&t| t == 4_000_000);
        assert_eq!(at_ceiling, Some(24), "{targets:?}");
    }

    #[test]
    fn test_jitter_from_our_own_queue_neither_lowers_nor_holds_the_rate() {
        // C-heavy (2026-12-15): jitter 7.8 ms at the start with little load, then 83-172 ms
        // from our pacer's queue, the RTT at its 100 ms baseline and no NACKs. Before, the
        // minimum baseline (7.8 ms) made that congestion, or held the climb as not clean
        let mut c = controller();
        let samples = (0..60u64).map(|i| Sample {
            jitter: Some(if i < 3 {
                Duration::from_micros(7_800)
            } else {
                MS * (83 + (i as u32 * 37) % 90)
            }),
            ..at_rate(3_000_000)
        });
        let d = run(&mut c, 0, samples);
        assert!(
            !d.iter()
                .any(|d| matches!(d.action, Action::Decrease { .. })),
            "no decrease"
        );
        assert!(
            !d.iter()
                .any(|d| matches!(d.hold, Some(HoldReason::NotClean { .. }))),
            "never held as not clean"
        );
        // It climbs to the cap (1.5 x the 3 Mbit/s sent, over the 4 Mbit/s ceiling)
        assert_eq!(d[59].target_bps, 4_000_000);
    }

    #[test]
    fn test_hold_reasons_at_the_ceiling_and_at_the_climb_cap() {
        let mut top = at_ceiling();
        let d = run(&mut top, 0, (0..3).map(|_| at_rate(3_000_000)));
        assert_eq!(d[2].hold, Some(HoldReason::Ceiling));
        assert_eq!(d[2].hold.unwrap().kind(), (0, 0));

        // Every second all IDR: nothing sent without the keyframes' bytes, the cap is the
        // floor (1.5 Mbit/s) under the 2 Mbit/s start
        let mut idrs = controller();
        let d = run(
            &mut idrs,
            0,
            (0..4).map(|_| Sample {
                keyframe: true,
                keyframe_bytes: 3_000_000 / 8,
                ..at_rate(3_000_000)
            }),
        );
        let reason = d[3].hold.expect("held");
        assert_eq!(
            reason,
            HoldReason::ClimbCap {
                cap_bps: f64::from(FLOOR_1080P30_BPS),
                peak_bps: Some(0.0)
            }
        );
        assert!(
            reason
                .to_string()
                .contains("without the keyframes' bytes, 0 kbit/s")
        );
        assert_eq!(d[3].target_bps, START_BPS);
    }

    #[test]
    fn test_moving_ticks_carry_no_hold_reason() {
        let mut c = controller();
        let d = run(
            &mut c,
            0,
            [at_rate(3_000_000), at_rate(3_000_000), sample(50)],
        );
        assert_eq!(d[1].action, Action::Increase);
        assert_eq!(d[1].hold, None);
        assert!(matches!(d[2].action, Action::Decrease { .. }));
        assert_eq!(d[2].hold, None);
    }

    fn decision(target_bps: u32, action: Action) -> Decision {
        Decision {
            target_bps,
            action,
            floor: None,
            freeze: None,
            hold: None,
            silence: None,
        }
    }

    #[test]
    fn test_applier_starts_at_once_then_one_change_a_second_over_5_percent() {
        let mut a = RateApplier::new(4_000_000);
        // The controller starts at 2 Mbit/s: applied on the first tick
        let first = a
            .update(S, &decision(2_000_000, Action::Hold))
            .expect("a change");
        assert_eq!(first.to_string(), "rate: 4000 → 2000 kbit/s (start)");
        // Under 5% away: nothing
        assert_eq!(
            a.update(S * 3, &decision(2_090_000, Action::Increase)),
            None
        );
        // 5% or more, but within a second of the last change: nothing yet
        let mut b = RateApplier::new(2_000_000);
        b.update(S, &decision(1_700_000, Action::Hold));
        assert_eq!(
            b.update(S + 500 * MS, &decision(1_445_000, Action::Hold)),
            None
        );
        assert!(
            b.update(S * 2, &decision(1_445_000, Action::Hold))
                .is_some()
        );
    }

    #[test]
    fn test_applier_reason_is_the_last_decision_that_moved_the_target() {
        let mut a = RateApplier::new(4_000_000);
        a.update(S, &decision(4_000_000, Action::Hold));
        let signal = Signal::Jitter {
            now: 24 * MS,
            baseline: 4 * MS,
        };
        let down = a
            .update(
                S * 2,
                &decision(3_400_000, Action::Decrease { viewer: 3, signal }),
            )
            .expect("a change");
        assert_eq!(
            down.to_string(),
            "rate: 4000 → 3400 kbit/s (viewer 3: jitter 24.0 ms vs 4.0 ms)"
        );
        // A climb too small to apply, then applied on a later tick that holds: still "clean"
        assert_eq!(
            a.update(S * 3, &decision(3_500_000, Action::Increase)),
            None
        );
        let up = a
            .update(S * 4, &decision(3_600_000, Action::Hold))
            .expect("a change");
        assert_eq!(up.reason, "the links are clean");
    }

    /// One "capture: second:" line of the encoder (newer recordings).
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct EncoderSecond {
        frames: u32,
        idrs: u32,
        skipped: u32,
        kbit_per_second: f64,
        p_avg_kb: f64,
        idr_avg_kb: f64,
        qp: Option<(f64, u8)>,
    }

    /// Reads `capture: second: 30 frames (1 IDR, 0 skipped), 15120 kbit/s | P avg 57.3 KB, IDR
    /// avg 148.0 KB | QP avg 41.8, max 42` (or `QP -`).
    fn parse_encoder_second(text: &str) -> Option<EncoderSecond> {
        let rest = text.strip_prefix("capture: second: ")?;
        let number = |s: &str| s.trim().parse::<f64>().ok();
        let (frames, rest) = rest.split_once(" frames (")?;
        let (idrs, rest) = rest.split_once(" IDR, ")?;
        let (skipped, rest) = rest.split_once(" skipped), ")?;
        let (rate, rest) = rest.split_once(" kbit/s | P avg ")?;
        let (p_avg, rest) = rest.split_once(" KB, IDR avg ")?;
        let (idr_avg, rest) = rest.split_once(" KB | ")?;
        let qp = rest
            .strip_prefix("QP avg ")
            .and_then(|q| q.split_once(", max "))
            .and_then(|(avg, max)| Some((number(avg)?, max.trim().parse::<u8>().ok()?)));
        Some(EncoderSecond {
            frames: frames.trim().parse().ok()?,
            idrs: idrs.trim().parse().ok()?,
            skipped: skipped.trim().parse().ok()?,
            kbit_per_second: number(rate)?,
            p_avg_kb: number(p_avg)?,
            idr_avg_kb: number(idr_avg)?,
            qp,
        })
    }

    #[test]
    fn test_encoder_second_lines_are_read() {
        let line = "capture: second: 30 frames (1 IDR, 2 skipped), 15120 kbit/s | P avg 57.3 KB, \
                    IDR avg 148.0 KB | QP avg 41.8, max 42";
        assert_eq!(
            parse_encoder_second(line),
            Some(EncoderSecond {
                frames: 30,
                idrs: 1,
                skipped: 2,
                kbit_per_second: 15_120.0,
                p_avg_kb: 57.3,
                idr_avg_kb: 148.0,
                qp: Some((41.8, 42)),
            })
        );
        let no_qp = "capture: second: 3 frames (0 IDR, 0 skipped), 80 kbit/s | P avg 3.3 KB, IDR \
                     avg 0.0 KB | QP -";
        assert_eq!(parse_encoder_second(no_qp).map(|e| e.qp), Some(None));
        assert_eq!(parse_encoder_second("capture:   encode: 292 frames"), None);
    }

    /// Reads a "rate: signals:" line back: the queue wait and each viewer's sample (with
    /// `at` zero: the caller sets it).
    fn parse_signals_line(text: &str) -> Option<(Duration, Vec<(u32, Sample)>)> {
        let rest = text.strip_prefix("rate: signals: ")?;
        let mut parts = rest.split(" | ");
        let ms = |v: &str| {
            v.parse::<f64>()
                .ok()
                .map(|m| Duration::from_secs_f64(m / 1000.0))
        };
        let wait = ms(parts.next()?.strip_prefix("wait_ms=")?)?;
        let mut viewers = Vec::new();
        for part in parts {
            let fields: HashMap<&str, &str> = part
                .split(' ')
                .filter_map(|kv| kv.split_once('='))
                .collect();
            let int = |k: &str| fields.get(k)?.parse::<u64>().ok();
            let report = int("report")? == 1;
            let sample = Sample {
                at: Duration::ZERO,
                packets_sent: int("sent")?,
                bytes_sent: int("bytes")?,
                packets_asked: int("asked")?,
                new_report: report,
                keyframe: int("kf")? == 1,
                keyframe_bytes: int("kf_bytes")?,
                rtt: fields.get("rtt_ms").and_then(|v| ms(v)),
                jitter: fields.get("jitter_ms").and_then(|v| ms(v)),
                report_loss: fields
                    .get("loss_pct")
                    .and_then(|v| v.parse::<f64>().ok())
                    .map(|p| p / 100.0),
            };
            viewers.push((u32::try_from(int("v")?).ok()?, sample));
        }
        Some((wait, viewers))
    }

    #[test]
    fn test_the_signals_line_reads_back_into_the_samples() {
        let mut c = controller();
        let first = Sample {
            at: S,
            rtt: Some(Duration::from_micros(100_400)),
            jitter: Some(Duration::from_micros(5_300)),
            report_loss: Some(0.0125),
            keyframe: true,
            keyframe_bytes: 87_000,
            ..sample(7)
        };
        let unheard = Sample {
            at: S,
            new_report: false,
            ..at_rate(1_500_000)
        };
        c.observe(1, first);
        c.observe(2, unheard);
        let line = c.signals_line(382 * MS, &[(1, first), (2, unheard)]);
        assert_eq!(
            line,
            "rate: signals: wait_ms=382.0 | v=1 sent=250 bytes=300000 kf=1 kf_bytes=87000 \
             asked=7 nack_pct=2.80 report=1 rtt_ms=100.4 rtt_base_ms=100.4 jitter_ms=5.3 \
             jitter_base_ms=- loss_pct=1.25 | v=2 sent=156 bytes=187500 kf=0 kf_bytes=0 \
             asked=0 nack_pct=0.00 report=0 rtt_ms=- rtt_base_ms=- jitter_ms=- \
             jitter_base_ms=- loss_pct=-"
        );
        let (wait, viewers) = parse_signals_line(&line).expect("reads");
        assert_eq!(wait, 382 * MS);
        let back = |s: Sample| Sample {
            at: Duration::ZERO,
            ..s
        };
        assert_eq!(viewers[0], (1, back(first)));
        // The second had no report: its report fields read as none
        assert_eq!(
            viewers[1],
            (
                2,
                Sample {
                    rtt: None,
                    jitter: None,
                    report_loss: None,
                    ..back(unheard)
                }
            )
        );
        assert_eq!(parse_signals_line("rate: hold: no viewer"), None);
    }

    /// The action of a decision, with its hold reason and events, for the replay's table.
    fn describe(d: &Decision) -> String {
        let mut action = match d.action {
            Action::Decrease { signal, .. } => format!("DECREASE ({signal})"),
            other => format!("{other:?}"),
        };
        if let Some(hold) = d.hold {
            action += &format!(" ({hold})");
        }
        match d.freeze {
            Some(FreezeEvent::Started { .. }) => action += "  [frozen]",
            Some(other) => action += &format!("  [unfrozen: {other:?}]"),
            None => {}
        }
        match d.floor {
            Some(FloorEvent::Entered { .. }) => action += "  [congested at the floor]",
            Some(FloorEvent::Left { after }) => {
                action += &format!("  [left the floor after {:.0} s]", after.as_secs_f64())
            }
            None => {}
        }
        action
    }

    /// Offline, open-loop replay of a recorded netem run, one tick per second from the
    /// subscription, printing each decision. Open loop: the recorded network never saw the
    /// lower rates, so only the first reaction is comparable.
    ///
    /// When the streamer logged its per-second "rate: signals:" lines, the controller gets
    /// exactly the samples it got then (every viewer). Older recordings: the browser's stats
    /// for viewer 1 (receiver.csv): sent = packets and bytes received in the second, asked =
    /// the browser's NACK messages (a lower bound of the unique packets: one NACK can ask for
    /// several), jitter as recorded (a new report every second), report loss = lost /
    /// (received + lost); the RTT from the streamer's 10 s "video: retransmission:" lines, held
    /// from each line on (coarse: none for the first ~10 s).
    ///   SS_REPLAY_DIR=<results dir> cargo test -p streamer-client replay -- --ignored --nocapture
    /// It ends with the decreases: how many, the first one's time and how many came from the
    /// jitter.
    #[test]
    #[ignore = "reads a recorded run named by SS_REPLAY_DIR"]
    fn replay_recorded_run() {
        let Some(dir) = std::env::var_os("SS_REPLAY_DIR").map(std::path::PathBuf::from) else {
            return;
        };
        let log = std::fs::read_to_string(dir.join("streamer.log")).expect("streamer.log");
        let t0: f64 = log
            .lines()
            .find_map(|l| {
                let (t, text) = l.split_once(' ')?;
                text.starts_with("video: subscribed")
                    .then(|| t.parse().ok())?
            })
            .expect("a subscription line");
        // Every line with its time from the subscription
        let lines: Vec<(f64, &str)> = log
            .lines()
            .filter_map(|l| {
                let (t, text) = l.split_once(' ')?;
                Some((t.parse::<f64>().ok()? - t0, text))
            })
            .collect();
        // The encoder's seconds, when the recording has them
        let encoder_seconds: Vec<(f64, EncoderSecond)> = lines
            .iter()
            .filter_map(|&(t, text)| Some((t, parse_encoder_second(text)?)))
            .collect();
        let encoder_at = |t: f64| {
            encoder_seconds
                .iter()
                .find(|(at, _)| *at > t - 1.0 && *at <= t)
                .map(|&(_, e)| e)
        };
        let recorded = log.lines().find_map(|l| {
            let (_, rest) = l.split_once("peak ")?;
            rest.split_once(" kbit/s")?.0.parse::<u32>().ok()
        });
        // The ceiling: SS_REPLAY_CEILING (bit/s), else the recording's own --bitrate (its
        // "peak N kbit/s" startup line), else 4 Mbit/s
        let ceiling = std::env::var("SS_REPLAY_CEILING")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .or(recorded.map(|k| k * 1000))
            .unwrap_or(4_000_000);
        println!("ceiling {} kbit/s", ceiling / 1000);
        let mut c = RateController::new(FLOOR_1080P30_BPS, ceiling, Tuning::default());
        // (time, decision) of every tick
        let mut decisions: Vec<(f64, Decision)> = Vec::new();
        let header = "  t(s)  sent kbit/s  nack%  jitter   RTT   RRloss  target  jbase  cap   IDR  \
                      produced  QP     action (why held)";
        let row = |t: f64, kbps: f64, nack: f64, s: &Sample, c: &RateController, d: &Decision| {
            let ms = |v: Option<Duration>| {
                v.map_or("-".to_owned(), |d| {
                    format!("{:.0}", d.as_secs_f64() * 1000.0)
                })
            };
            let (produced, qp) = encoder_at(t).map_or(("-".to_owned(), "-".to_owned()), |e| {
                (
                    format!("{:.0}", e.kbit_per_second),
                    e.qp.map_or("-".to_owned(), |(avg, max)| format!("{avg:.0}/{max}")),
                )
            });
            let jitter_base = c
                .viewers
                .values()
                .next()
                .and_then(|v| v.jitter_base.median());
            println!(
                "{t:6.1} {kbps:9.0} {nack:6.1} {:>6}ms {:>5} {:6.1}% {:7} {:>5} {:5.0} {:>4}  \
                 {produced:>8}  {qp:>5}  {}",
                ms(s.jitter),
                ms(s.rtt),
                s.report_loss.unwrap_or(0.0) * 100.0,
                d.target_bps / 1000,
                ms(jitter_base),
                c.last_cap / 1000.0,
                if s.keyframe { "yes" } else { "" },
                describe(d)
            );
        };

        let signals: Vec<(f64, Vec<(u32, Sample)>)> = lines
            .iter()
            .filter_map(|&(t, text)| Some((t, parse_signals_line(text)?.1)))
            .collect();
        if !signals.is_empty() {
            println!(
                "source: the streamer's per-second signals ({} ticks)",
                signals.len()
            );
            println!("{header}");
            let mut previous: Option<f64> = None;
            for (t, samples) in &signals {
                let at = Duration::from_secs_f64(t.max(0.0));
                for &(viewer, sample) in samples {
                    c.observe(viewer, Sample { at, ..sample });
                }
                let d = c.tick(at);
                if let Some(&(_, first)) = samples.first() {
                    let interval = previous.map_or(1.0, |p| (t - p).max(0.001));
                    let kbps = first.bytes_sent as f64 * 8.0 / interval / 1000.0;
                    let nack =
                        100.0 * first.packets_asked as f64 / first.packets_sent.max(1) as f64;
                    row(*t, kbps, nack, &first, &c, &d);
                }
                previous = Some(*t);
                decisions.push((*t, d));
            }
        } else {
            // The 10 s encode lines' IDR average (KB), by the time each window ends
            let idr_windows: Vec<(f64, f64)> = lines
                .iter()
                .filter_map(|&(t, text)| {
                    let rest = text.strip_prefix("capture:   encode: ")?;
                    let (_, rest) = rest.split_once(" IDR, avg ")?;
                    let (kb, _) = rest.split_once(" KB")?;
                    Some((t, kb.parse::<f64>().ok()?))
                })
                .collect();
            // An IDR's size near `t` (bytes): the encoder's second when the recording has it,
            // else the IDR average of the 10 s window around `t`
            let idr_bytes_at = |t: f64| {
                encoder_at(t)
                    .filter(|e| e.idrs > 0)
                    .map(|e| e.idr_avg_kb)
                    .or_else(|| {
                        idr_windows
                            .iter()
                            .filter(|&&(_, kb)| kb > 0.0)
                            .min_by(|a, b| {
                                let off = |end: f64| (end - 5.0 - t).abs();
                                off(a.0).total_cmp(&off(b.0))
                            })
                            .map(|&(_, kb)| kb)
                    })
                    .map(|kb| kb * 1000.0)
            };
            // The RTT of the 10 s link lines, held from each line on
            let rtts: Vec<(f64, Duration)> = lines
                .iter()
                .filter_map(|&(t, text)| {
                    let rest = text.strip_prefix("video: retransmission: ")?;
                    let (_, rest) = rest.split_once(", RTT ")?;
                    let (ms, _) = rest.split_once(" ms")?;
                    Some((t, Duration::from_millis(ms.parse().ok()?)))
                })
                .collect();
            let rtt_at = |t: f64| rtts.iter().rev().find(|(at, _)| *at <= t).map(|&(_, r)| r);
            println!(
                "source: receiver.csv (viewer 1); RTT from {} 10 s link lines, coarse",
                rtts.len()
            );
            if encoder_seconds.is_empty() && idr_windows.is_empty() {
                println!("no IDR sizes in the log: the keyframes' bytes count as 0");
            }
            println!("{header}");
            let csv = std::fs::read_to_string(dir.join("receiver.csv")).expect("receiver.csv");
            let mut csv_lines = csv.lines();
            let names: Vec<&str> = csv_lines.next().expect("header").split(',').collect();
            let col = |name: &str| names.iter().position(|h| *h == name).expect(name);
            let (wall, recv, bytes, lost, nack, jitter, keyframes) = (
                col("wall"),
                col("packetsReceived"),
                col("bytesReceived"),
                col("packetsLost"),
                col("nackCount"),
                col("jitter"),
                col("keyFramesDecoded"),
            );
            let num = |v: &str| v.parse::<f64>().unwrap_or(0.0);
            let rows: Vec<Vec<f64>> = csv_lines.map(|l| l.split(',').map(num).collect()).collect();
            let mut prev: Option<&Vec<f64>> = None;
            let mut second = 1.0;
            for r in &rows {
                let t = r[wall] - t0;
                if t < second {
                    continue;
                }
                if let Some(p) = prev {
                    let sent = (r[recv] - p[recv]).max(0.0) as u64;
                    let sent_bytes = (r[bytes] - p[bytes]).max(0.0) as u64;
                    let asked = (r[nack] - p[nack]).max(0.0) as u64;
                    let keyframes_decoded = (r[keyframes] - p[keyframes]).max(0.0);
                    let keyframe_bytes = idr_bytes_at(t)
                        .map_or(0, |b| (b * keyframes_decoded) as u64)
                        .min(sent_bytes);
                    let lost = (r[lost] - p[lost]).max(0.0);
                    let at = Duration::from_secs_f64(t);
                    let sample = Sample {
                        at,
                        packets_sent: sent,
                        bytes_sent: sent_bytes,
                        packets_asked: asked,
                        new_report: true,
                        keyframe: keyframes_decoded > 0.0,
                        keyframe_bytes,
                        rtt: rtt_at(t),
                        jitter: Some(Duration::from_secs_f64(r[jitter])),
                        report_loss: Some((lost / (sent as f64 + lost).max(1.0)).min(1.0)),
                    };
                    c.observe(1, sample);
                    let d = c.tick(at);
                    let interval = t - (p[wall] - t0);
                    let kbps = sent_bytes as f64 * 8.0 / interval.max(0.001) / 1000.0;
                    row(
                        t,
                        kbps,
                        100.0 * asked as f64 / sent.max(1) as f64,
                        &sample,
                        &c,
                        &d,
                    );
                    decisions.push((t, d));
                }
                prev = Some(r);
                second = t.floor() + 1.0;
            }
        }
        let decreases: Vec<(f64, Signal)> = decisions
            .iter()
            .filter_map(|(t, d)| match d.action {
                Action::Decrease { signal, .. } => Some((*t, signal)),
                _ => None,
            })
            .collect();
        let jitter = decreases
            .iter()
            .filter(|(_, s)| matches!(s, Signal::Jitter { .. }))
            .count();
        println!(
            "decreases: {}{}; {jitter} from the jitter",
            decreases.len(),
            decreases.first().map_or(String::new(), |(t, s)| format!(
                ", the first at {t:.1} s ({s})"
            ))
        );
        if let Some(&(t, _)) = decisions.last() {
            println!(
                "congested at the floor: {:.0} s in total",
                c.congested_at_floor(Duration::from_secs_f64(t.max(0.0)))
                    .as_secs_f64()
            );
        }
    }
}
