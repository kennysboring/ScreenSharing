//! The encoder's target rate from the viewers' link feedback: AIMD on the worst viewer.
//!
//! One encoder feeds every viewer, so the most congested link sets the rate. Per viewer, each
//! sample (about one a second) gives the share of sent packets the browser asked for again
//! (NACK), the RTT and the jitter; the receiver report's loss only backs the NACK signal up,
//! because retransmissions and reordering distort the receiver's count. A viewer is:
//! - congested: NACKs ask for 5% or more of the packets (over 2 s), or for 2 samples in a row
//!   the RTT is 150 ms over its baseline or the jitter 4 times its baseline and 15 ms over it,
//!   or the report loses 10% while NACKs ask for 2% or more;
//! - clean: NACKs under 2%, RTT under baseline + 50 ms, jitter under twice its baseline + 5 ms;
//! - otherwise neither, and the rate holds.
//!
//! A delay must last: one IDR's burst through a tight link raises the jitter for one sample,
//! and that is our own doing, not congestion.
//!
//! Random loss of about 1% (Wi-Fi, a noisy path) shows as NACKs for about 1% of the packets,
//! with no delay: clean, so it never lowers the rate. Baselines are the minimum over the last
//! 30 s of the samples that looked clean (a congested sample would raise the baseline to the
//! congestion and hide it). A path that really changed has no clean sample for 30 s: the
//! window empties and the next sample becomes the new baseline.
//!
//! Congested: the target drops to 0.85 of itself, then nothing changes for 2 s (the feedback
//! lags by an RTT and a report interval). Clean: it climbs by 5% of the ceiling per second. It
//! stays within the floor and the ceiling (the `--bitrate`).
//!
//! Pure: time is a `Duration` on the caller's clock; nothing here reads a clock or does I/O.

use std::{collections::HashMap, collections::VecDeque, time::Duration};

/// Lowest target: below this a moving screen is not readable anyway.
pub const DEFAULT_FLOOR_BPS: u32 = 500_000;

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
    /// Receiver report loss that counts (with NACKs at `nack_clean` or more)
    pub report_loss_congested: f64,
    /// Samples in a row a delay signal (RTT, jitter) must show before it counts
    pub delay_persistence: u32,
    /// A viewer without a sample for this long is left out
    pub stale_after: Duration,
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
            report_loss_congested: 0.10,
            delay_persistence: 2,
            stale_after: Duration::from_secs(3),
        }
    }
}

/// One viewer's link over the last interval.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub at: Duration,
    /// Packets sent in the interval (new ones, not resends)
    pub packets_sent: u64,
    /// Packets the browser's NACKs asked for in the interval
    pub packets_asked: u64,
    pub rtt: Option<Duration>,
    pub jitter: Option<Duration>,
    /// The latest receiver report's loss fraction (0..=1)
    pub report_loss: Option<f64>,
}

/// How a viewer's link looks now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Condition {
    Clean,
    Neither,
    Congested,
}

/// Why a viewer is congested (the first signal that says so).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Signal {
    Nacks(f64),
    Rtt { now: Duration, baseline: Duration },
    Jitter { now: Duration, baseline: Duration },
    ReportLoss(f64),
}

/// A sliding-window minimum of `(at, value)` samples.
#[derive(Debug, Default, Clone)]
struct WindowMin {
    samples: VecDeque<(Duration, Duration)>,
}

impl WindowMin {
    fn push(&mut self, at: Duration, value: Duration, window: Duration) {
        self.samples.push_back((at, value));
        while self
            .samples
            .front()
            .is_some_and(|&(t, _)| at.saturating_sub(t) > window)
        {
            self.samples.pop_front();
        }
    }

    fn min(&self) -> Option<Duration> {
        self.samples.iter().map(|&(_, v)| v).min()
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

/// Whether `value` looks clean against the baseline `base` (and so may enter it: a congestion
/// never becomes the baseline).
fn clean_rtt(value: Duration, base: Option<Duration>, tuning: &Tuning) -> bool {
    base.is_none_or(|base| value < base + tuning.rtt_rise_clean)
}

fn clean_jitter(value: Duration, base: Option<Duration>) -> bool {
    base.is_none_or(|base| value.as_secs_f64() < base.as_secs_f64() * 2.0 + 0.005)
}

/// One viewer's recent samples and baselines.
#[derive(Debug, Default, Clone)]
struct Viewer {
    recent: VecDeque<Sample>,
    rtt_base: WindowMin,
    jitter_base: WindowMin,
    /// Samples in a row with a delay signal, and the latest one
    delay_streak: u32,
    last_delay: Option<Signal>,
}

impl Viewer {
    fn observe(&mut self, sample: Sample, tuning: &Tuning) {
        self.rtt_base.expire(sample.at, tuning.rtt_baseline_window);
        self.jitter_base
            .expire(sample.at, tuning.jitter_baseline_window);
        if let Some(rtt) = sample.rtt
            && clean_rtt(rtt, self.rtt_base.min(), tuning)
        {
            self.rtt_base
                .push(sample.at, rtt, tuning.rtt_baseline_window);
        }
        if let Some(jitter) = sample.jitter
            && clean_jitter(jitter, self.jitter_base.min())
        {
            self.jitter_base
                .push(sample.at, jitter, tuning.jitter_baseline_window);
        }
        self.last_delay = self.delay_signal(&sample, tuning);
        self.delay_streak = if self.last_delay.is_some() {
            self.delay_streak + 1
        } else {
            0
        };
        self.recent.push_back(sample);
        while self
            .recent
            .front()
            .is_some_and(|s| sample.at.saturating_sub(s.at) >= tuning.nack_window)
        {
            self.recent.pop_front();
        }
    }

    fn last(&self) -> Option<&Sample> {
        self.recent.back()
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

    /// Whether `sample` shows a delay rise against the baselines (RTT first).
    fn delay_signal(&self, sample: &Sample, tuning: &Tuning) -> Option<Signal> {
        if let Some((now, baseline)) = sample.rtt.zip(self.rtt_base.min())
            && now >= baseline + tuning.rtt_rise_congested
        {
            return Some(Signal::Rtt { now, baseline });
        }
        if let Some((now, baseline)) = sample.jitter.zip(self.jitter_base.min())
            && now.as_secs_f64() >= baseline.as_secs_f64() * tuning.jitter_factor
            && now >= baseline + tuning.jitter_rise
        {
            return Some(Signal::Jitter { now, baseline });
        }
        None
    }

    fn condition(&self, tuning: &Tuning) -> (Condition, Option<Signal>) {
        let Some(last) = self.last() else {
            return (Condition::Neither, None);
        };
        let nacks = self.nack_share();
        let rtt = last.rtt.zip(self.rtt_base.min());
        let jitter = last.jitter.zip(self.jitter_base.min());

        if nacks >= tuning.nack_congested {
            return (Condition::Congested, Some(Signal::Nacks(nacks)));
        }
        if self.delay_streak >= tuning.delay_persistence
            && let Some(signal) = self.last_delay
        {
            return (Condition::Congested, Some(signal));
        }
        if let Some(loss) = last.report_loss
            && loss >= tuning.report_loss_congested
            && nacks >= tuning.nack_clean
        {
            return (Condition::Congested, Some(Signal::ReportLoss(loss)));
        }

        let rtt_clean = rtt.is_none_or(|(now, base)| clean_rtt(now, Some(base), tuning));
        let jitter_clean = jitter.is_none_or(|(now, base)| clean_jitter(now, Some(base)));
        if nacks < tuning.nack_clean && rtt_clean && jitter_clean {
            (Condition::Clean, None)
        } else {
            (Condition::Neither, None)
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
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decision {
    pub target_bps: u32,
    pub action: Action,
}

/// The target rate of the shared encoder, from every viewer's samples.
#[derive(Debug, Clone)]
pub struct RateController {
    tuning: Tuning,
    floor_bps: f64,
    ceiling_bps: f64,
    target_bps: f64,
    viewers: HashMap<u32, Viewer>,
    last_decrease: Option<Duration>,
    last_tick: Option<Duration>,
}

impl RateController {
    /// Starts at the ceiling (the `--bitrate`).
    pub fn new(floor_bps: u32, ceiling_bps: u32, tuning: Tuning) -> Self {
        let ceiling = f64::from(ceiling_bps.max(floor_bps));
        Self {
            tuning,
            floor_bps: f64::from(floor_bps),
            ceiling_bps: ceiling,
            target_bps: ceiling,
            viewers: HashMap::new(),
            last_decrease: None,
            last_tick: None,
        }
    }

    pub fn target_bps(&self) -> u32 {
        self.target_bps.round() as u32
    }

    /// A new sample of `viewer`'s link.
    pub fn observe(&mut self, viewer: u32, sample: Sample) {
        let tuning = self.tuning;
        self.viewers
            .entry(viewer)
            .or_default()
            .observe(sample, &tuning);
    }

    /// The viewer left.
    pub fn forget(&mut self, viewer: u32) {
        self.viewers.remove(&viewer);
    }

    /// Decides at `now` from the latest samples of the viewers heard from recently.
    pub fn tick(&mut self, now: Duration) -> Decision {
        let elapsed = self
            .last_tick
            .map_or(Duration::ZERO, |last| now.saturating_sub(last))
            .min(Duration::from_secs(1));
        self.last_tick = Some(now);

        let tuning = self.tuning;
        let worst = self
            .viewers
            .iter()
            .filter(|(_, v)| {
                v.last()
                    .is_some_and(|s| now.saturating_sub(s.at) <= tuning.stale_after)
            })
            .map(|(&id, v)| (id, v.condition(&tuning)))
            .max_by_key(|&(id, (condition, _))| (condition, std::cmp::Reverse(id)));

        let holding = self
            .last_decrease
            .is_some_and(|at| now.saturating_sub(at) < tuning.hold_after_decrease);
        let action = match worst {
            Some((viewer, (Condition::Congested, Some(signal)))) => {
                if holding {
                    Action::Waiting
                } else {
                    self.target_bps =
                        (self.target_bps * tuning.decrease_factor).max(self.floor_bps);
                    self.last_decrease = Some(now);
                    Action::Decrease { viewer, signal }
                }
            }
            Some((_, (Condition::Clean, _))) if !holding => {
                let step = self.ceiling_bps * tuning.increase_per_second * elapsed.as_secs_f64();
                if step > 0.0 && self.target_bps < self.ceiling_bps {
                    self.target_bps = (self.target_bps + step).min(self.ceiling_bps);
                    Action::Increase
                } else {
                    Action::Hold
                }
            }
            _ => Action::Hold,
        };
        Decision {
            target_bps: self.target_bps(),
            action,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);
    const MS: Duration = Duration::from_millis(1);

    fn controller() -> RateController {
        RateController::new(DEFAULT_FLOOR_BPS, 4_000_000, Tuning::default())
    }

    /// A clean second: 250 packets, `asked` of them NACKed, 100 ms RTT, 5 ms jitter.
    fn sample(at: Duration, asked: u64) -> Sample {
        Sample {
            at,
            packets_sent: 250,
            packets_asked: asked,
            rtt: Some(100 * MS),
            jitter: Some(5 * MS),
            report_loss: Some(asked as f64 / 250.0),
        }
    }

    /// Feeds one viewer `samples` one second apart from `start`, ticking after each.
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

    #[test]
    fn test_random_one_percent_loss_never_lowers_the_rate() {
        let mut c = controller();
        // ~1% of the packets NACKed, sometimes 2 in a second, no delay change
        let decisions = run(
            &mut c,
            0,
            (0..120).map(|i| sample(Duration::ZERO, [2, 3, 2, 4, 3][i % 5])),
        );
        assert!(
            decisions.iter().all(|d| d.target_bps == 4_000_000),
            "stays at the ceiling"
        );
        assert!(
            !decisions
                .iter()
                .any(|d| matches!(d.action, Action::Decrease { .. }))
        );
    }

    #[test]
    fn test_nacks_over_5_percent_lower_by_15_percent_then_wait_2_s() {
        let mut c = controller();
        run(&mut c, 0, (0..5).map(|_| sample(Duration::ZERO, 0)));
        let d = run(&mut c, 5, (0..4).map(|_| sample(Duration::ZERO, 25)));
        assert!(matches!(
            d[0].action,
            Action::Decrease {
                viewer: 1,
                signal: Signal::Nacks(_)
            }
        ));
        assert_eq!(d[0].target_bps, 3_400_000);
        // 1 s later still congested: waits
        assert_eq!(d[1].action, Action::Waiting);
        assert_eq!(d[1].target_bps, 3_400_000);
        // 2 s after the decrease: the next one
        assert_eq!(d[2].target_bps, 2_890_000);
    }

    #[test]
    fn test_rtt_and_jitter_rises_are_congestion() {
        let mut c = controller();
        run(&mut c, 0, (0..10).map(|_| sample(Duration::ZERO, 0)));
        let mut late = sample(Duration::ZERO, 0);
        late.rtt = Some(260 * MS);
        let d = run(&mut c, 10, [late, late]);
        assert_eq!(d[0].action, Action::Hold, "one sample is not enough");
        assert!(
            matches!(
                d[1].action,
                Action::Decrease {
                    signal: Signal::Rtt { .. },
                    ..
                }
            ),
            "{d:?}"
        );

        let mut c = controller();
        run(&mut c, 0, (0..10).map(|_| sample(Duration::ZERO, 0)));
        let mut jittery = sample(Duration::ZERO, 0);
        jittery.jitter = Some(25 * MS);
        let d = run(&mut c, 10, [jittery, jittery]);
        assert!(
            matches!(
                d[1].action,
                Action::Decrease {
                    signal: Signal::Jitter { .. },
                    ..
                }
            ),
            "{d:?}"
        );
    }

    #[test]
    fn test_one_second_jitter_spikes_from_idr_bursts_are_not_congestion() {
        // A spike every 3 s (a requested IDR through a tight link), clean in between
        let mut c = controller();
        let mut spike = sample(Duration::ZERO, 0);
        spike.jitter = Some(20 * MS);
        let quiet = sample(Duration::ZERO, 0);
        let d = run(
            &mut c,
            0,
            (0..60).map(|i| if i % 3 == 2 { spike } else { quiet }),
        );
        assert!(
            !d.iter()
                .any(|d| matches!(d.action, Action::Decrease { .. }))
        );
        assert_eq!(d.last().unwrap().target_bps, 4_000_000);
    }

    #[test]
    fn test_a_small_jitter_rise_is_not_congestion() {
        // 4x but only 9 ms over a 3 ms baseline: noise, not a queue
        let mut c = controller();
        let mut quiet = sample(Duration::ZERO, 0);
        quiet.jitter = Some(3 * MS);
        run(&mut c, 0, (0..10).map(|_| quiet));
        let mut noisy = quiet;
        noisy.jitter = Some(12 * MS);
        let d = run(&mut c, 10, [noisy]);
        assert!(!matches!(d[0].action, Action::Decrease { .. }));
    }

    #[test]
    fn test_report_loss_counts_only_with_nacks() {
        let mut c = controller();
        let mut lossy = sample(Duration::ZERO, 0);
        // The receiver says 20% but asked for nothing again: distorted count, not acted on
        lossy.report_loss = Some(0.2);
        let d = run(&mut c, 0, [lossy]);
        assert!(!matches!(d[0].action, Action::Decrease { .. }));
        // With NACKs for 2.4% over the 2 s window (under their own 5%), the report backs them up
        let mut backed = sample(Duration::ZERO, 12);
        backed.report_loss = Some(0.2);
        let d = run(&mut c, 1, [backed]);
        assert!(
            matches!(
                d[0].action,
                Action::Decrease {
                    signal: Signal::ReportLoss(_),
                    ..
                }
            ),
            "{d:?}"
        );
    }

    #[test]
    fn test_a_long_congestion_does_not_become_the_baseline() {
        let mut c = controller();
        run(&mut c, 0, (0..10).map(|_| sample(Duration::ZERO, 0)));
        // 25 s of 25 ms jitter: still congestion at the end (a decrease, or the wait after one)
        let mut jittery = sample(Duration::ZERO, 0);
        jittery.jitter = Some(25 * MS);
        let d = run(&mut c, 10, (0..25).map(|_| jittery));
        assert!(
            matches!(d[24].action, Action::Decrease { .. } | Action::Waiting),
            "{:?}",
            d[24]
        );
    }

    #[test]
    fn test_a_path_that_changed_for_good_becomes_the_new_baseline() {
        let mut c = controller();
        run(&mut c, 0, (0..10).map(|_| sample(Duration::ZERO, 0)));
        // The RTT goes from 100 to 300 ms and stays: congestion at first, then, once 30 s
        // pass without a clean sample, the new normal
        let mut far = sample(Duration::ZERO, 0);
        far.rtt = Some(300 * MS);
        let d = run(&mut c, 10, (0..45).map(|_| far));
        assert!(matches!(
            d[1].action,
            Action::Decrease {
                signal: Signal::Rtt { .. },
                ..
            }
        ));
        assert_eq!(d[44].action, Action::Increase, "{:?}", d[44]);
    }

    #[test]
    fn test_climbs_5_percent_of_the_ceiling_per_second_to_the_ceiling() {
        let mut c = controller();
        c.target_bps = 1_000_000.0;
        let d = run(&mut c, 0, (0..20).map(|_| sample(Duration::ZERO, 0)));
        // The first tick has no elapsed time; then +200 kbit/s per second
        assert_eq!(d[1].target_bps, 1_200_000);
        assert_eq!(d[5].target_bps, 2_000_000);
        assert_eq!(d[19].target_bps, 4_000_000, "capped at the ceiling");
    }

    #[test]
    fn test_no_climb_during_the_wait_after_a_decrease() {
        let mut c = controller();
        let d = run(
            &mut c,
            0,
            [sample(Duration::ZERO, 30), sample(Duration::ZERO, 0)],
        );
        assert!(matches!(d[0].action, Action::Decrease { .. }));
        // The NACK window still holds the bad second, and the wait is on anyway
        assert_ne!(d[1].action, Action::Increase);
        assert_eq!(d[1].target_bps, d[0].target_bps);
    }

    #[test]
    fn test_never_below_the_floor() {
        let mut c = controller();
        let d = run(&mut c, 0, (0..60).map(|_| sample(Duration::ZERO, 50)));
        assert_eq!(d.last().unwrap().target_bps, DEFAULT_FLOOR_BPS);
    }

    #[test]
    fn test_the_worst_viewer_decides_and_stale_ones_are_left_out() {
        let mut c = controller();
        for t in 0..5 {
            c.observe(
                1,
                Sample {
                    at: S * t,
                    ..sample(Duration::ZERO, 0)
                },
            );
            c.observe(
                2,
                Sample {
                    at: S * t,
                    ..sample(Duration::ZERO, 40)
                },
            );
            c.tick(S * t);
        }
        assert!(c.target_bps() < 4_000_000, "viewer 2 pulls it down");
        let low = c.target_bps();
        // Viewer 2 goes silent: after 3 s it no longer counts, and viewer 1 is clean
        let mut last = c.tick(S * 5);
        for t in 5..15 {
            c.observe(
                1,
                Sample {
                    at: S * t,
                    ..sample(Duration::ZERO, 0)
                },
            );
            last = c.tick(S * t);
        }
        assert_eq!(last.action, Action::Increase);
        assert!(last.target_bps > low);
        c.forget(1);
        c.forget(2);
        assert_eq!(c.tick(S * 16).action, Action::Hold, "nobody to listen to");
    }

    /// Offline, open-loop replay of a recorded netem run: feeds the controller what the
    /// browser's stats recorded, one sample per second from the subscription, and prints each
    /// decision. Open loop: the recorded network never saw the lower rates, so only the first
    /// reaction is comparable. From the receiver CSV: sent = packets received in the second,
    /// asked = the browser's NACK messages (a lower bound: one NACK can ask for several),
    /// jitter as recorded, report loss = lost / (received + lost); no RTT was recorded.
    ///   SS_REPLAY_DIR=<results dir> cargo test -p streamer-client replay -- --ignored --nocapture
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
        let csv = std::fs::read_to_string(dir.join("receiver.csv")).expect("receiver.csv");
        let mut lines = csv.lines();
        let header: Vec<&str> = lines.next().expect("header").split(',').collect();
        let col = |name: &str| header.iter().position(|h| *h == name).expect(name);
        let (wall, recv, lost, nack, jitter) = (
            col("wall"),
            col("packetsReceived"),
            col("packetsLost"),
            col("nackCount"),
            col("jitter"),
        );
        let num = |v: &str| v.parse::<f64>().unwrap_or(0.0);
        let rows: Vec<Vec<f64>> = lines.map(|l| l.split(',').map(num).collect()).collect();

        let mut c = RateController::new(DEFAULT_FLOOR_BPS, 4_000_000, Tuning::default());
        let mut prev: Option<&Vec<f64>> = None;
        let mut second = 1.0;
        println!("  t(s)  sent asked  nack%  jitter  RRloss  target kbit/s  action");
        for row in &rows {
            let t = row[wall] - t0;
            if t < second {
                continue;
            }
            if let Some(p) = prev {
                let sent = (row[recv] - p[recv]).max(0.0) as u64;
                let asked = (row[nack] - p[nack]).max(0.0) as u64;
                let lost = (row[lost] - p[lost]).max(0.0);
                let report_loss = (lost / (sent as f64 + lost).max(1.0)).min(1.0);
                let at = Duration::from_secs_f64(t);
                let jitter = Duration::from_secs_f64(row[jitter]);
                c.observe(
                    1,
                    Sample {
                        at,
                        packets_sent: sent,
                        packets_asked: asked,
                        rtt: None,
                        jitter: Some(jitter),
                        report_loss: Some(report_loss),
                    },
                );
                let d = c.tick(at);
                let viewer = &c.viewers[&1];
                let base = viewer.jitter_base.min().unwrap_or_default();
                let (condition, _) = viewer.condition(&c.tuning);
                let action = match d.action {
                    Action::Decrease { signal, .. } => format!("DECREASE ({signal:?})"),
                    other => format!("{other:?}"),
                };
                println!(
                    "{t:6.1} {sent:5} {asked:5} {:6.1} {:6.1}ms (base {:4.1}) {:6.1}% {:9}  {condition:?} {action}",
                    100.0 * asked as f64 / sent.max(1) as f64,
                    jitter.as_secs_f64() * 1000.0,
                    base.as_secs_f64() * 1000.0,
                    report_loss * 100.0,
                    d.target_bps / 1000
                );
            }
            prev = Some(row);
            second = t.floor() + 1.0;
        }
    }
}
