//! An IDR without waiting for the browser's PLI (item 51; studied as C2 in item 50, see the
//! example `first-overflow`).
//!
//! When a tight link's buffer overflows, the picture freezes at the first packet that never
//! comes; the browser asks for a keyframe only 3 s later. The streamer knows sooner: a receiver
//! report says the browser lost packets, and the NACK responder refuses to resend what it asks
//! for because it left over a second ago ("too old": nothing will complete the frame any more).
//! Either branch of [`Rule`], over the same report interval or two neighbouring ones in any
//! order, asks for ONE IDR:
//! - (a) one in twenty of the packets lost, and any refusal;
//! - (c) one in fifty lost, and 5 refusals or more in the two intervals together;
//!
//! and for both:
//! - the loss is the browser's own count over the interval (its cumulative loss per packet the
//!   highest sequence number advanced), not the report's fraction, which counts late packets;
//! - it goes out once the sessions' queue is under ~100 ms, 1 s after the evidence at the
//!   latest, and never sooner after another IDR than [`MIN_FORCED_IDR_INTERVAL`];
//! - a PLI (or FIR) that comes first cancels it, and so does any IDR encoded meanwhile: both
//!   already bring what it would; a PLI spends the evidence too;
//! - at most one every 5 s: evidence that completes sooner is not kept for later (it can only
//!   count again with a new report).
//!
//! The loss was 10% at item 51. A netem run of E2 (2026-12-17, 12:58) lost 8.65% in the one
//! report, with 36 resends refused before it, and froze for 4.0 s until the PLI. In the simulator
//! (200 seeds, `rate-sim --loss-threshold`) 10, 7 and 5% give E2's first stall 3.5, 3.5 and 2.5 s
//! at the 90th percentile (4.0 without the rule), 1.0 in the median each, and none ever asks on a
//! link with room (C, G, I1, J, F, I2). With every report in the controller's samples (the same
//! day) the three give 2.5 s; the mean over the run is 1.07, 1.01 and 0.97 s.
//!
//! (c) came from a netem run of E2 (2026-12-23, 14:42): the one report of the overflow lost
//! 3.59% with ~14 refusals in its interval, and the picture froze for 4.0 s until the PLI. In the
//! simulator (200 seeds, `rate-sim --union`) the union takes E2's first stall at the 90th
//! percentile from 2.5 to 2.0 s (its worst 4.5 -> 4.0, the median 1.0 either way) and A's from
//! 4.0 to 3.5 s; it never asks on a link with room, and H's PLIs on top of its IDRs stay one.
//! A refusal count alone, without a loss (studied, not taken), triggers on J and on H with the
//! picture whole.
//!
//! The IDR may lose packets in the link's buffer, which the sessions' queue does not show, and
//! only another one or the PLI mends that. The rule cannot tell a broken picture from one a
//! periodic IDR just mended: 51 of 129 triggers on E2 are for nothing (42 of 116 with (a) alone,
//! 16 of 78 at 10%); on A 4 of 169, on H none. On a
//! link under the floor's rate (E) it triggers every 5-6 s and helps nothing: drop 35.7 -> 36.8%.
//!
//! The encoder is shared, so the pending IDR and the 5 s are too; the evidence is each viewer's.
//! Pure logic: times are on one clock of the caller's. The rate simulator runs this same code.

use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

/// The least time between requested IDRs (the encoder's `IdrScheduler`, and this rule).
pub const MIN_FORCED_IDR_INTERVAL: Duration = Duration::from_secs(1);
/// How often the counters are read and the pending IDR looked at.
pub const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// A report losing this much by the browser's own count is in the signals line, rule or not.
const LOSSY_REPORT: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rule {
    /// (a): the share of the packets a report interval must lose, with any refusal
    pub loss: f64,
    /// (c), if any: a smaller loss with more refusals
    pub low_loss: Option<LowLoss>,
    /// The loss and the refusal may be this many report intervals apart (0: the same one)
    pub apart: usize,
    /// The longest wait in the sessions' queues must be under this...
    pub queue_below: Duration,
    /// ...or the evidence this old
    pub max_wait: Duration,
    /// Between two proactive IDRs
    pub cooldown: Duration,
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            loss: LOSSY_REPORT,
            low_loss: Some(LowLoss::default()),
            apart: 1,
            queue_below: Duration::from_millis(100),
            max_wait: Duration::from_secs(1),
            cooldown: Duration::from_secs(5),
        }
    }
}

/// Branch (c) of [`Rule`]: this loss, with at least this many refusals over the intervals
/// looked at (added up).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LowLoss {
    pub loss: f64,
    pub too_old: u64,
}

impl Default for LowLoss {
    fn default() -> Self {
        Self {
            loss: 0.02,
            too_old: 5,
        }
    }
}

/// Which branch of [`Rule`] asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Branch {
    /// The loss of [`Rule::loss`] and any refusal
    A,
    /// [`Rule::low_loss`]
    C,
}

impl std::fmt::Display for Branch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Branch::A => "a",
            Branch::C => "c",
        })
    }
}

impl Rule {
    /// The branch that `loss` (the highest of the intervals looked at) and `too_old` (their
    /// refusals added up) meet, (a) first.
    pub fn branch(&self, loss: f64, too_old: u64) -> Option<Branch> {
        if loss >= self.loss && too_old > 0 {
            Some(Branch::A)
        } else if self
            .low_loss
            .is_some_and(|c| loss >= c.loss && too_old >= c.too_old.max(1))
        {
            Some(Branch::C)
        } else {
            None
        }
    }
}

/// A viewer's counters, cumulative since its session started.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Totals {
    /// When the session started (its times in the signals line count from there)
    pub started: Duration,
    /// PLIs and FIRs received
    pub keyframe_requests: u64,
    /// Resends refused as too old, and when the latest was
    pub too_old: u64,
    pub too_old_at: Duration,
    pub report: Option<ReportTotals>,
}

/// The latest receiver report's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReportTotals {
    pub at: Duration,
    /// Its number, from the session's first
    pub number: u64,
    /// The extended highest sequence number received, and the packets lost in all
    pub highest: u32,
    pub lost: i64,
    /// [`Totals::too_old`] when it came
    pub too_old: u64,
}

/// What happened since the last signals line, in seconds of the session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Marks {
    /// Resends refused as too old: how many, the first and the last
    pub too_old: u64,
    pub too_old_span: Option<(Duration, Duration)>,
    /// Reports losing 5% or more by the browser's own count: when, the share
    pub lossy_reports: Vec<(Duration, f64)>,
}

impl std::fmt::Display for Marks {
    /// `key=value` fields for the signals line: `too_old=12 too_old_s=7.42-7.93
    /// lossy_rr_s=7.61:20.9%` (more than one report: commas), `-` for none.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "too_old={} too_old_s=", self.too_old)?;
        match self.too_old_span {
            Some((first, last)) => {
                write!(f, "{:.2}-{:.2}", first.as_secs_f64(), last.as_secs_f64())?
            }
            None => f.write_str("-")?,
        }
        f.write_str(" lossy_rr_s=")?;
        if self.lossy_reports.is_empty() {
            return f.write_str("-");
        }
        for (i, (at, loss)) in self.lossy_reports.iter().enumerate() {
            let comma = if i > 0 { "," } else { "" };
            write!(f, "{comma}{:.2}:{:.1}%", at.as_secs_f64(), loss * 100.0)?;
        }
        Ok(())
    }
}

/// An IDR to ask for now, and why.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Trigger {
    pub viewer: u32,
    /// The branch of the rule that asked
    pub rule: Branch,
    /// The lossy report's share, and the refusals of the intervals looked at
    pub loss: f64,
    pub too_old: u64,
    /// The longest wait in the sessions' queues now
    pub wait: Duration,
}

impl std::fmt::Display for Trigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "keyframe: proactive (rule {}, loss {:.1}%, too old {}, pacer wait {} ms)",
            self.rule,
            self.loss * 100.0,
            self.too_old,
            self.wait.as_millis()
        )
    }
}

#[derive(Debug, Default)]
struct Viewer {
    last: Totals,
    /// The latest report intervals: the share lost, the refusals; the newest last
    intervals: VecDeque<(f64, u64)>,
    marks: Marks,
}

#[derive(Debug, Clone, Copy)]
struct Armed {
    at: Duration,
    viewer: u32,
    rule: Branch,
    loss: f64,
    too_old: u64,
}

/// The rule over every viewer. Without a rule (`None`) it only keeps the [`Marks`].
#[derive(Debug, Default)]
pub struct ProactiveIdr {
    rule: Option<Rule>,
    viewers: HashMap<u32, Viewer>,
    armed: Option<Armed>,
    last_trigger: Option<Duration>,
}

impl ProactiveIdr {
    pub fn new(rule: Option<Rule>) -> Self {
        Self {
            rule,
            ..Self::default()
        }
    }

    /// `viewer`'s counters at `now`.
    pub fn observe(&mut self, viewer: u32, now: Duration, totals: Totals) {
        let v = self.viewers.entry(viewer).or_default();
        let last = std::mem::replace(&mut v.last, totals);
        let refused = totals.too_old.saturating_sub(last.too_old);
        if refused > 0 {
            let at = totals.too_old_at.saturating_sub(totals.started);
            v.marks.too_old += refused;
            let first = v.marks.too_old_span.map_or(at, |(first, _)| first);
            v.marks.too_old_span = Some((first, at));
        }
        let mut evidence = None;
        // The first report has no interval before it
        if let Some((a, b)) = last.report.zip(totals.report)
            && b.number != a.number
        {
            let expected = b.highest.wrapping_sub(a.highest);
            let lost = (b.lost - a.lost).max(0);
            let loss = if expected > 0 {
                (lost as f64 / f64::from(expected)).min(1.0)
            } else {
                0.0
            };
            if loss >= LOSSY_REPORT {
                let at = b.at.saturating_sub(totals.started);
                v.marks.lossy_reports.push((at, loss));
            }
            if let Some(rule) = self.rule {
                v.intervals
                    .push_back((loss, b.too_old.saturating_sub(a.too_old)));
                while v.intervals.len() > rule.apart + 1 {
                    v.intervals.pop_front();
                }
                let loss = v.intervals.iter().map(|i| i.0).fold(0.0, f64::max);
                let too_old: u64 = v.intervals.iter().map(|i| i.1).sum();
                evidence = rule.branch(loss, too_old).map(|b| (b, loss, too_old));
            }
        }
        if totals.keyframe_requests != last.keyframe_requests {
            // The browser asked by itself: its IDR is on the way
            v.intervals.clear();
            self.armed = None;
            return;
        }
        let Some((branch, loss, too_old)) = evidence else {
            return;
        };
        let cooling = self
            .rule
            .zip(self.last_trigger)
            .is_some_and(|(rule, last)| now.saturating_sub(last) < rule.cooldown);
        if !cooling && self.armed.is_none() {
            // Spent: the next IDR needs both again
            v.intervals.clear();
            self.armed = Some(Armed {
                at: now,
                viewer,
                rule: branch,
                loss,
                too_old,
            });
        }
    }

    /// `viewer` left.
    pub fn forget(&mut self, viewer: u32) {
        self.viewers.remove(&viewer);
        if self.armed.is_some_and(|a| a.viewer == viewer) {
            self.armed = None;
        }
    }

    /// The IDR to ask for at `now`, if it is time: `wait` is the longest wait in the sessions'
    /// queues, `last_idr` when the encoder last put an IDR out.
    pub fn poll(
        &mut self,
        now: Duration,
        wait: Duration,
        last_idr: Option<Duration>,
    ) -> Option<Trigger> {
        let (rule, armed) = self.rule.zip(self.armed)?;
        if last_idr.is_some_and(|at| at > armed.at) {
            self.armed = None;
            return None;
        }
        let too_soon = last_idr.is_some_and(|at| now.saturating_sub(at) < MIN_FORCED_IDR_INTERVAL);
        let waited = now.saturating_sub(armed.at) >= rule.max_wait;
        if too_soon || (wait >= rule.queue_below && !waited) {
            return None;
        }
        self.armed = None;
        self.last_trigger = Some(now);
        Some(Trigger {
            viewer: armed.viewer,
            rule: armed.rule,
            loss: armed.loss,
            too_old: armed.too_old,
            wait,
        })
    }

    /// `viewer`'s marks since the last call.
    pub fn take_marks(&mut self, viewer: u32) -> Marks {
        self.viewers
            .get_mut(&viewer)
            .map(|v| std::mem::take(&mut v.marks))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const S: Duration = Duration::from_secs(1);
    const CLEAR: Duration = Duration::ZERO;

    /// A viewer whose session started at 10 s, reporting every second 100 packets more.
    struct Link {
        totals: Totals,
        now: Duration,
    }

    impl Link {
        fn new() -> Self {
            let mut link = Self {
                totals: Totals {
                    started: 10 * S,
                    ..Totals::default()
                },
                now: 10 * S,
            };
            link.report(0, 0);
            link
        }

        /// A second later, a report: `lost` of its 100 packets, `refused` since the last one.
        fn report(&mut self, lost: i64, refused: u64) {
            self.now += S;
            let before = self.totals.report;
            self.refuse(refused);
            self.totals.report = Some(ReportTotals {
                at: self.now,
                number: before.map_or(1, |r| r.number + 1),
                highest: before.map_or(100, |r| r.highest.wrapping_add(100)),
                lost: before.map_or(0, |r| r.lost) + lost,
                too_old: self.totals.too_old,
            });
        }

        fn refuse(&mut self, n: u64) {
            self.totals.too_old += n;
            if n > 0 {
                self.totals.too_old_at = self.now - 100 * MS;
            }
        }
    }

    /// Each report interval (lost of 100, refused) in turn; whether the last one armed it.
    fn fires(intervals: &[(i64, u64)]) -> Option<Trigger> {
        fires_with(Rule::default(), intervals)
    }

    /// [`fires`] with `rule`.
    fn fires_with(rule: Rule, intervals: &[(i64, u64)]) -> Option<Trigger> {
        let mut rule = ProactiveIdr::new(Some(rule));
        let mut link = Link::new();
        rule.observe(1, link.now, link.totals);
        for (i, &(lost, refused)) in intervals.iter().enumerate() {
            link.report(lost, refused);
            rule.observe(1, link.now, link.totals);
            let trigger = rule.poll(link.now, CLEAR, None);
            if i + 1 == intervals.len() {
                return trigger;
            }
            assert_eq!(trigger, None, "{i}");
        }
        None
    }

    #[test]
    fn test_loss_and_refusals_in_the_same_or_neighbouring_reports_in_any_order() {
        let same = fires(&[(12, 5)]).expect("the same interval");
        assert_eq!((same.too_old, same.viewer), (5, 1));
        assert!((same.loss - 0.12).abs() < 1e-9);
        assert!(fires(&[(12, 0), (0, 5)]).is_some(), "the refusals next");
        assert!(fires(&[(0, 5), (12, 0)]).is_some(), "the loss next");
        assert_eq!(fires(&[(12, 0), (0, 0), (0, 5)]), None, "two apart");
        assert_eq!(fires(&[(0, 5), (0, 0), (12, 0)]), None, "two apart");
        assert!(
            fires(&[(5, 5)]).is_some(),
            "5% (the netem run of E2: 8.65%)"
        );
        assert_eq!(fires(&[(4, 4)]), None, "under 5%, under 5 refused");
        assert_eq!(fires(&[(30, 0)]), None, "nothing refused");
    }

    /// The branch that asked, for the intervals of [`fires`].
    fn branch(intervals: &[(i64, u64)]) -> Option<Branch> {
        fires(intervals).map(|t| t.rule)
    }

    #[test]
    fn test_branch_a_is_5_percent_lost_with_any_refusal() {
        assert_eq!(branch(&[(5, 1)]), Some(Branch::A));
        assert_eq!(branch(&[(12, 0), (0, 1)]), Some(Branch::A), "neighbours");
        // Both met: (a) is the one named
        assert_eq!(branch(&[(20, 40)]), Some(Branch::A));
        let without_c = Rule {
            low_loss: None,
            ..Rule::default()
        };
        assert!(fires_with(without_c, &[(5, 1)]).is_some());
        assert_eq!(fires_with(without_c, &[(4, 5)]), None, "(a) alone");
    }

    #[test]
    fn test_branch_c_is_2_percent_lost_with_5_refusals_over_two_reports() {
        assert_eq!(branch(&[(2, 5)]), Some(Branch::C));
        assert_eq!(branch(&[(4, 30)]), Some(Branch::C));
        // E2's netem run of 2026-12-23: 3.59% and ~14 refused in the one report of the overflow
        assert_eq!(branch(&[(0, 0), (4, 14)]), Some(Branch::C));
        // The refusals of the two neighbouring intervals add up, in any order
        assert_eq!(branch(&[(3, 2), (0, 3)]), Some(Branch::C));
        assert_eq!(branch(&[(0, 4), (3, 1)]), Some(Branch::C));
        let c = fires(&[(3, 2), (0, 3)]).expect("(c)");
        assert_eq!((c.too_old, c.viewer), (5, 1));
        assert!((c.loss - 0.03).abs() < 1e-9);
        assert_eq!(
            c.to_string(),
            "keyframe: proactive (rule c, loss 3.0%, too old 5, pacer wait 0 ms)"
        );
    }

    #[test]
    fn test_branch_c_needs_2_percent_and_5_refusals() {
        assert_eq!(fires(&[(1, 50)]), None, "1% lost");
        assert_eq!(fires(&[(1, 20), (1, 20)]), None, "1% in each");
        assert_eq!(fires(&[(4, 4)]), None, "4 refused");
        assert_eq!(fires(&[(4, 2), (0, 2)]), None, "4 refused in the two");
        // Only two intervals count: the third one back is out
        assert_eq!(fires(&[(3, 3), (0, 0), (0, 3)]), None, "two apart");
    }

    #[test]
    fn test_late_packets_that_come_by_the_next_report_are_not_a_loss_of_both() {
        // 12 counted lost at one report, all back by the next: the next interval lost nothing
        assert_eq!(fires(&[(0, 0), (-12, 5)]), None);
    }

    #[test]
    fn test_the_first_report_is_only_the_start_of_an_interval() {
        let mut rule = ProactiveIdr::new(Some(Rule::default()));
        let mut link = Link::new();
        link.totals.report = None;
        link.report(50, 50);
        rule.observe(1, link.now, link.totals);
        assert_eq!(rule.poll(link.now, CLEAR, None), None);
    }

    fn armed() -> (ProactiveIdr, Link) {
        let mut rule = ProactiveIdr::new(Some(Rule::default()));
        let mut link = Link::new();
        rule.observe(1, link.now, link.totals);
        link.report(20, 5);
        rule.observe(1, link.now, link.totals);
        (rule, link)
    }

    #[test]
    fn test_it_waits_for_the_queue_one_second_at_most() {
        let (mut rule, link) = armed();
        assert_eq!(rule.poll(link.now, 100 * MS, None), None);
        assert!(rule.poll(link.now + 20 * MS, 99 * MS, None).is_some());
        let (mut rule, link) = armed();
        assert_eq!(rule.poll(link.now + 980 * MS, 400 * MS, None), None);
        let late = rule.poll(link.now + S, 400 * MS, None).expect("1 s");
        assert_eq!(
            late.to_string(),
            "keyframe: proactive (rule a, loss 20.0%, too old 5, pacer wait 400 ms)"
        );
        assert_eq!(rule.poll(link.now + S, CLEAR, None), None, "once");
    }

    #[test]
    fn test_one_second_after_the_last_idr_and_not_after_one_encoded_meanwhile() {
        let (mut rule, link) = armed();
        let before = Some(link.now - 400 * MS);
        assert_eq!(rule.poll(link.now + 580 * MS, CLEAR, before), None);
        assert!(rule.poll(link.now + 600 * MS, CLEAR, before).is_some());
        let (mut rule, link) = armed();
        let meanwhile = Some(link.now + 10 * MS);
        assert_eq!(rule.poll(link.now + 20 * MS, CLEAR, meanwhile), None);
        assert_eq!(rule.poll(link.now + 2 * S, CLEAR, meanwhile), None, "gone");
    }

    #[test]
    fn test_a_pli_cancels_it_and_spends_the_evidence() {
        let (mut rule, mut link) = armed();
        link.totals.keyframe_requests += 1;
        rule.observe(1, link.now + 20 * MS, link.totals);
        assert_eq!(rule.poll(link.now + 20 * MS, CLEAR, None), None);
        // A loss, a PLI, then only the refusals: nothing
        let mut rule = ProactiveIdr::new(Some(Rule::default()));
        let mut link = Link::new();
        rule.observe(1, link.now, link.totals);
        link.report(20, 0);
        rule.observe(1, link.now, link.totals);
        link.totals.keyframe_requests += 1;
        rule.observe(1, link.now + 20 * MS, link.totals);
        link.report(0, 9);
        rule.observe(1, link.now, link.totals);
        assert_eq!(rule.poll(link.now, CLEAR, None), None);
    }

    #[test]
    fn test_at_most_one_every_5_s_whoever_lost() {
        let (mut rule, mut link) = armed();
        let first = link.now;
        assert!(rule.poll(first, CLEAR, None).is_some());
        let mut again = Vec::new();
        for _ in 0..7 {
            link.report(20, 5);
            for viewer in [1, 2] {
                rule.observe(viewer, link.now, link.totals);
            }
            if rule.poll(link.now, CLEAR, None).is_some() {
                again.push(link.now - first);
            }
        }
        assert_eq!(again, [5 * S]);
    }

    #[test]
    fn test_a_viewer_that_left_asks_for_nothing() {
        let (mut rule, link) = armed();
        rule.forget(1);
        assert_eq!(rule.poll(link.now, CLEAR, None), None);
    }

    #[test]
    fn test_the_marks_say_when_in_the_session_with_or_without_the_rule() {
        for mut rule in [
            ProactiveIdr::new(None),
            ProactiveIdr::new(Some(Rule::default())),
        ] {
            let mut link = Link::new();
            rule.observe(1, link.now, link.totals);
            assert_eq!(
                rule.take_marks(1).to_string(),
                "too_old=0 too_old_s=- lossy_rr_s=-"
            );
            link.refuse(3);
            rule.observe(1, link.now, link.totals);
            link.report(21, 4);
            rule.observe(1, link.now, link.totals);
            // The session started at 10 s: the report at 2 s of it
            assert_eq!(
                rule.take_marks(1).to_string(),
                "too_old=7 too_old_s=0.90-1.90 lossy_rr_s=2.00:21.0%"
            );
            assert_eq!(rule.take_marks(1), Marks::default(), "taken");
        }
    }
}
