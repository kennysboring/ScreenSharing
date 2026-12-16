//! The rate controller exactly as it was at commit 7490a6f (2026-12-15), the one the netem runs
//! of that day recorded: the simulator's "before" (`rate_sim::Baseline7490a6f`). Frozen: never
//! edit it; its tests and its documentation stay in git history (`git show
//! 7490a6f:crates/streamer-client/src/rate_adapt.rs`). The controller of this build is
//! `rate_adapt`.
#![allow(dead_code)]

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
